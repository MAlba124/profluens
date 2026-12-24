//! Uncompressed audio sample tables that a hostile or unusual file declares.

#![cfg(feature = "mp4_demux")]
// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::time::Duration;

use profluens_containers::mp4::Mp4Reader;
use profluens_containers::mp4::reader::Tables;

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// A QuickTime `twos` 8-bit mono sound entry, one octet a frame.
fn twos() -> Vec<u8> {
    let mut body = vec![0u8; 8];
    body.extend([0u8; 8]);
    body.extend(1u16.to_be_bytes());
    body.extend(8u16.to_be_bytes());
    body.extend([0u8; 4]);
    body.extend((8000u32 << 16).to_be_bytes());
    boxed(b"twos", &body)
}

/// An AAC sound entry, a family with decoder priming.
fn mp4a() -> Vec<u8> {
    let mut body = vec![0u8; 28];
    body[7] = 1;
    body[16..18].copy_from_slice(&[0, 2]);
    body[24..26].copy_from_slice(&48_000u16.to_be_bytes());
    let mut esds = vec![0x03, 22, 0, 1, 0, 0x04, 17, 0x40];
    esds.extend([0u8; 12]);
    esds.extend([0x05, 2, 0x11, 0x90]);
    body.extend(full(b"esds", &esds));
    boxed(b"mp4a", &body)
}

/// A sound track at 8 kHz whose tables are given raw.
struct Shape<'a> {
    entry: &'a [u8],
    stsz: &'a [u8],
    stts: &'a [u8],
    stsc: &'a [u8],
    chunks: &'a [u32],
    ctts: Option<&'a [u8]>,
    frames: u32,
    /// The `elst` rows `(segment, media_time)`, none for no list.
    edits: &'a [(u32, i32)],
}

/// A sound track whose tables are given raw, over one chunk at `offset`, with the `elst` rows
/// `(segment, media_time)` when given.
fn movie(
    stsz: &[u8],
    stts: &[u8],
    stsc: &[u8],
    frames: u32,
    offset: u32,
    edits: &[(u32, i32)],
) -> Vec<u8> {
    let entry = twos();
    let chunks = [offset];
    movie_of(&Shape { entry: &entry, stsz, stts, stsc, chunks: &chunks, ctts: None, frames, edits })
}

fn movie_of(shape: &Shape<'_>) -> Vec<u8> {
    let Shape { entry, stsz, stts, stsc, chunks, ctts, frames, edits } = *shape;
    let mut stco = be32(&[chunks.len() as u32]);
    stco.extend(be32(chunks));
    let mut stbl = [
        full(b"stsd", &[&be32(&[1])[..], entry].concat()),
        full(b"stts", stts),
        full(b"stsz", stsz),
        full(b"stsc", stsc),
        full(b"stco", &stco),
    ]
    .concat();
    if let Some(ctts) = ctts {
        stbl.extend(full(b"ctts", ctts));
    }
    let mut mdhd = vec![0u8; 8];
    mdhd.extend(be32(&[8000, frames, 0]));
    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(b"soun");
    hdlr.extend([0u8; 13]);
    let mut tkhd = vec![0u8; 8];
    tkhd.extend(be32(&[1, 0, frames]));
    tkhd.extend([0u8; 60]);
    let mdia = [full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), boxed(b"minf", &boxed(b"stbl", &stbl))]
        .concat();
    let mut elst = be32(&[edits.len() as u32]);
    for &(segment, media) in edits {
        elst.extend(be32(&[segment, media as u32, 0x0001_0000]));
    }
    let edts = if edits.is_empty() { Vec::new() } else { boxed(b"edts", &full(b"elst", &elst)) };
    let trak = [full(b"tkhd", &tkhd), edts, boxed(b"mdia", &mdia)].concat();
    let trak = boxed(b"trak", &trak);
    let mut mvhd = vec![0u8; 8];
    mvhd.extend(be32(&[1000, 0]));
    mvhd.extend([0u8; 80]);
    let moov = boxed(b"moov", &[full(b"mvhd", &mvhd), trak].concat());
    [boxed(b"ftyp", b"isom\0\0\0\0isom"), moov].concat()
}

#[test]
fn a_billion_pcm_frames_resolve_as_their_groups_in_bounded_time() {
    const FRAMES: u32 = 1 << 30;
    let head = movie(
        &be32(&[1, FRAMES]),
        &be32(&[1, FRAMES, 1]),
        &be32(&[1, 1, FRAMES, 1]),
        FRAMES,
        4096,
        &[],
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let reader = Mp4Reader::new(&head).expect("resolves");
        let tables = reader.tables();
        let n = tables.samples().len();
        let first = tables.samples().next().expect("a sample");
        assert_eq!(tables.tracks()[0].bitrate, 64_000, "a constant size times its count");
        let _ = tx.send((n, first.offset(), first.size()));
    });
    match rx.recv_timeout(Duration::from_secs(8)) {
        Ok((n, offset, size)) => {
            assert_eq!(n, (FRAMES / 1024) as usize, "one group of 1024 frames a sample");
            assert_eq!((offset, size), (4096, 1024));
        }
        Err(_) => panic!("a billion frames walked one by one"),
    }
}

#[test]
fn a_pcm_track_with_a_per_sample_size_table_resolves() {
    let head =
        movie(&be32(&[0, 4, 2, 2, 2, 2]), &be32(&[1, 4, 2]), &be32(&[1, 1, 4, 1]), 4, 4096, &[]);
    let reader = Mp4Reader::new(&head).expect("a per-sample table folds one sample an entry");
    let tables = reader.tables();
    let sizes: Vec<_> = tables.samples().map(|s| (s.offset(), s.size())).collect();
    assert_eq!(sizes, [(4096, 2), (4098, 2), (4100, 2), (4102, 2)]);
    assert_eq!(tables.tracks()[0].entry.pcm.map(|p| p.frame), Some(1));
    let t = &tables.tracks()[0];
    assert_eq!((t.bitrate, t.entry.bit_depth), (128_000, 8), "8 octets over half a millisecond");
}

const SECOND: u64 = 1_000_000_000;

/// 8 kHz PCM at octet 4096 in groups of 1024 frames.
fn grouped(frames: u32, edits: &[(u32, i32)]) -> Vec<u8> {
    let (sizes, times, chunk) =
        (be32(&[1, frames]), be32(&[1, frames, 1]), be32(&[1, 1, frames, 1]));
    movie(&sizes, &times, &chunk, frames, 4096, edits)
}

/// 8 kHz PCM at octet 4096 in samples of 1024 frames each, as the tables state them.
fn per_sample(frames: u32, edits: &[(u32, i32)]) -> Vec<u8> {
    let count = frames / 1024;
    let (sizes, times, chunk) =
        (be32(&[1024, count]), be32(&[1, count, 1024]), be32(&[1, 1, count, 1]));
    movie(&sizes, &times, &chunk, frames, 4096, edits)
}

/// Each sample's offset and its stamp less the declared delay in ns, and the delay in ticks.
fn presented(head: &[u8]) -> (Vec<(u64, i128)>, i64) {
    let reader = Mp4Reader::new(head).expect("resolves");
    let tables = reader.tables();
    let track = &tables.tracks()[0];
    let delay_ns = i128::from(track.stamp_ns(0)) - i128::from(track.stamp_ns(-track.delay_ticks()));
    let out = tables
        .samples()
        .map(|s| (s.offset(), i128::from(track.stamp_ns(s.pts())) - delay_ns))
        .collect();
    (out, track.delay_ticks())
}

/// 4096 frames, the edit from frame 2500 or 2048. The groups wholly before it are left out, the
/// one it splits is kept with what the edit cuts of it as its delay, less than a group.
#[test]
fn pcm_before_its_first_edit_is_left_out_but_the_group_it_splits() {
    for (form, head) in [
        ("grouped", grouped(4096, &[(200, 2500)])),
        ("per sample", per_sample(4096, &[(200, 2500)])),
    ] {
        let (out, delay) = presented(&head);
        assert_eq!(delay, 452, "{form} {out:?}");
        assert_eq!(out, [(4096 + 2048, -56_500_000), (4096 + 3072, 71_500_000)], "{form}");
    }
    for (form, head) in [
        ("grouped", grouped(4096, &[(256, 2048)])),
        ("per sample", per_sample(4096, &[(256, 2048)])),
    ] {
        let (out, delay) = presented(&head);
        assert_eq!(delay, 0, "{form} {out:?}");
        assert_eq!(out, [(4096 + 2048, 0), (4096 + 3072, 128_000_000)], "{form}");
    }
}

/// PCM trimmed 5 s into its media. A seek to 3 s restarts at the group presented across 3 s,
/// not the trim before it.
#[test]
fn a_seek_in_trimmed_pcm_restarts_within_a_group_of_its_point() {
    let head = grouped(80_000, &[(5_000, 40_000)]);
    let reader = Mp4Reader::new(&head).expect("resolves");
    let tables = reader.tables();
    let point = 3 * SECOND;
    let restart = tables.restart(point, point, &|_| true);
    let presented_at = 4096 + 40_000 + 3 * 8_000;
    assert!(
        restart.to_byte <= presented_at && presented_at < restart.to_byte + 1024,
        "restart at byte {} for the frame presented at byte {presented_at}",
        restart.to_byte,
    );
    assert_eq!(tables.tracks()[0].delay_ticks(), 40_000 - 39 * 1024);
}

/// An empty second, then the media from 0.5 s. Nothing the edit cuts is presented, the group it
/// splits included, so the audio starts with the first group wholly inside the edit.
#[test]
fn pcm_cut_by_an_edit_behind_an_empty_edit_is_not_presented() {
    let (out, delay) = presented(&grouped(80_000, &[(1_000, -1), (5_000, 4_000)]));
    assert_eq!((delay, out[0]), (0, (4096 + 4096, 1_012_000_000)), "{:?}", &out[..3]);
}

/// Eight samples of 1024 octets at 0 1024 2048 2560 3072 4096 5120 6144, from three `stts` runs.
fn runs(entry: &[u8], ctts: Option<&[u8]>, edits: &[(u32, i32)]) -> Vec<u8> {
    movie_of(&Shape {
        entry,
        stsz: &be32(&[1024, 8]),
        stts: &be32(&[3, 2, 1024, 2, 512, 4, 1024]),
        stsc: &be32(&[1, 1, 8, 1]),
        chunks: &[4096],
        ctts,
        frames: 7168,
        edits,
    })
}

/// 4000 frames of PCM in chunks of 1000, a group each.
fn chunked(edits: &[(u32, i32)]) -> Vec<u8> {
    movie_of(&Shape {
        entry: &twos(),
        stsz: &be32(&[1, 4000]),
        stts: &be32(&[1, 4000, 1]),
        stsc: &be32(&[1, 1, 1000, 1]),
        chunks: &[4096, 6000, 8000, 10_000],
        ctts: None,
        frames: 4000,
        edits,
    })
}

/// Audio without priming split in the second of three `stts` runs keeps one sample, the same
/// read off the runs as walked through a `ctts` of zeros.
#[test]
fn a_split_in_a_second_stts_run_keeps_one_sample_with_or_without_a_ctts() {
    let (pcm, zeros) = (twos(), be32(&[1, 8, 0]));
    let (out, delay) = presented(&runs(&pcm, None, &[(100, 2700)]));
    assert_eq!(delay, 140, "{out:?}");
    assert_eq!(out[..2], [(4096 + 3 * 1024, -17_500_000), (4096 + 4 * 1024, 46_500_000)]);
    for media in [2700, 2560, 100, 0] {
        let direct = presented(&runs(&pcm, None, &[(100, media)]));
        assert_eq!(presented(&runs(&pcm, Some(&zeros), &[(100, media)])), direct, "at {media}");
    }
}

/// The tracks of a head declare for every shape of table the delay its folded tables declare.
#[test]
fn tracks_of_declares_the_delay_the_folded_tables_declare() {
    let (pcm, aac, zeros) = (twos(), mp4a(), be32(&[1, 8, 0]));
    let cases = [
        ("no edit list", grouped(4096, &[]), 0),
        ("an edit at media 0", per_sample(4096, &[(200, 0)]), 0),
        ("primed", runs(&aac, None, &[(100, 2700)]), 2700),
        ("grouped", grouped(80_000, &[(5_000, 40_000)]), 64),
        ("one sample an entry", per_sample(4096, &[(200, 2500)]), 452),
        ("behind an empty edit", grouped(80_000, &[(1_000, -1), (5_000, 4_000)]), 0),
        ("on a group start", grouped(4096, &[(256, 2048)]), 0),
        ("on a sample start", runs(&pcm, None, &[(100, 2560)]), 0),
        ("at the end of the media", runs(&pcm, None, &[(100, 7168)]), 7168),
        ("past the end of the media", runs(&pcm, None, &[(100, 9000)]), 9000),
        ("grouped past the end", grouped(4096, &[(100, 5000)]), 5000),
        ("chunk groups", chunked(&[(200, 2500)]), 500),
        ("several stts runs", runs(&pcm, None, &[(100, 2700)]), 140),
        ("a ctts of zeros", runs(&pcm, Some(&zeros), &[(100, 2700)]), 140),
    ];
    for (shape, head, want) in cases {
        let described = Tables::tracks_of(&head).expect("tracks")[0].delay_ticks();
        let reader = Mp4Reader::new(&head).expect("resolves");
        let folded = reader.tables().tracks()[0].delay_ticks();
        assert_eq!((described, folded), (want, want), "{shape}");
    }
}

/// `head` with an `mvex` behind its track, a fragmented movie's.
fn fragmented(head: &[u8]) -> Vec<u8> {
    let ftyp = 20;
    let mvex = boxed(b"mvex", &full(b"trex", &be32(&[1, 1, 0, 0, 0])));
    [&head[..ftyp], &boxed(b"moov", &[&head[ftyp + 8..], &mvex[..]].concat())[..]].concat()
}

/// Tables that state no sample, fewer times than samples or chunks short of their entries, as a
/// head rebuilt without its tables holds them, leave the delay of trimmed PCM unknown. A
/// fragmented movie's tables state no sample and it keeps the media time its fragments take.
#[test]
fn tables_short_of_their_samples_leave_the_delay_of_trimmed_pcm_unknown() {
    let (entry, edits) = (twos(), [(200, 2500)]);
    let shape = |stsz: &[u8], stts: &[u8], stsc: &[u8], chunks: &[u32]| {
        let frames = 4096;
        movie_of(&Shape {
            entry: &entry,
            stsz,
            stts,
            stsc,
            chunks,
            ctts: None,
            frames,
            edits: &edits,
        })
    };
    let (empty, four, grouped) = (be32(&[0]), be32(&[1024, 4]), be32(&[1, 4096]));
    let (times, one_chunk, frames) =
        (be32(&[1, 4, 1024]), be32(&[1, 1, 4, 1]), be32(&[1, 4096, 1]));
    let no_sample = shape(&be32(&[1024, 0]), &times, &empty, &[]);
    let cases = [
        ("no sample", no_sample.clone()),
        ("no time", shape(&four, &empty, &one_chunk, &[4096])),
        ("fewer times", shape(&four, &be32(&[1, 2, 1024]), &one_chunk, &[4096])),
        ("no chunk", shape(&grouped, &frames, &empty, &[])),
        ("no chunk map", shape(&grouped, &frames, &empty, &[4096])),
    ];
    for (form, head) in cases {
        assert_eq!(Tables::tracks_of(&head).expect("tracks")[0].delay_ticks(), 0, "{form}");
    }
    let whole = shape(&four, &times, &one_chunk, &[4096]);
    assert_eq!(Tables::tracks_of(&whole).expect("tracks")[0].delay_ticks(), 452);
    let fragments = Tables::tracks_of(&fragmented(&no_sample)).expect("tracks");
    assert_eq!(fragments[0].delay_ticks(), 2500);
}

/// The ticks each sample of `head` lasts, its frames at octet 4096 on, read as pushed.
fn spans(head: &[u8], frames: usize) -> Vec<Option<i64>> {
    let mut file = head.to_vec();
    file.resize(4096 + frames, 0x80);
    let mut reader = Mp4Reader::new(&file).expect("resolves");
    reader.push_bytes(&file);
    std::iter::from_fn(|| reader.next_sample().map(|s| s.span)).collect()
}

/// 2600 frames in groups of 1024, the last group 552, each lasting the frames it holds, as a
/// table of one sample a group states them too.
#[test]
fn a_pcm_group_lasts_the_frames_it_holds() {
    assert_eq!(spans(&grouped(2600, &[]), 2600), [Some(1024), Some(1024), Some(552)]);
    let (sizes, times, chunk) =
        (be32(&[0, 3, 1024, 1024, 552]), be32(&[2, 2, 1024, 1, 552]), be32(&[1, 1, 3, 1]));
    let head = movie(&sizes, &times, &chunk, 2600, 4096, &[]);
    assert_eq!(spans(&head, 2600), [Some(1024), Some(1024), Some(552)]);
}

/// A 96 kHz track whose entry holds the low 16 bits of its rate, the `mdhd` timescale has it all.
#[test]
fn a_rate_the_entry_cannot_hold_is_the_timescale_of_the_track() {
    let mut head =
        movie(&be32(&[1, 100]), &be32(&[1, 100, 1]), &be32(&[1, 1, 100, 1]), 100, 4096, &[]);
    let body_of = |head: &[u8], kind: &[u8; 4]| {
        head.windows(4).position(|name| name == kind).expect("the box") + 4
    };
    let (mdhd, twos) = (body_of(&head, b"mdhd"), body_of(&head, b"twos"));
    head[mdhd + 12..mdhd + 16].copy_from_slice(&96_000u32.to_be_bytes());
    head[twos + 24..twos + 28].copy_from_slice(&(96_000u32 << 16).to_be_bytes());
    let tables = Tables::resolve(&head, &[], Default::default()).expect("resolves");
    let entry = &tables.tracks()[0].entry;
    assert_eq!((entry.family, entry.sample_rate), ("audio/raw", 96_000));
}
