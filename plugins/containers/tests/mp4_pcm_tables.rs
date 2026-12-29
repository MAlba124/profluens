//! Uncompressed audio sample tables that a hostile or unusual file declares.

#![cfg(feature = "mp4_demux")]
// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::time::Duration;

use profluens_containers::mp4::Mp4Reader;
use profluens_containers::mp4::reader::{Sample, Tables, Track};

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

/// Each sample's offset and the time the edit presents it at in ns, and what the edit cuts of
/// the one it splits in ticks.
fn presented(head: &[u8]) -> (Vec<(u64, i128)>, i64) {
    let reader = Mp4Reader::new(head).expect("resolves");
    let tables = reader.tables();
    let track = &tables.tracks()[0];
    let ns = |ticks: i64| i128::from(ticks) * 1_000_000_000 / i128::from(track.timescale);
    let out = tables.samples().map(|s| (s.offset(), ns(s.pts()))).collect();
    (out, track.split_ticks())
}

/// 4096 frames, the edit from frame 2500 or 2048. The groups wholly before it are left out, the
/// one it splits is kept, what the edit cuts of it is less than a group.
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
    assert_eq!(tables.tracks()[0].split_ticks(), 40_000 - 39 * 1024);
}

/// An empty second, then the media from 0.5 s. The group the edit splits is kept for its rest, as
/// without the empty edit. What is cut of it is no delay, that cuts ahead of 0 alone.
#[test]
fn pcm_cut_by_an_edit_behind_an_empty_edit_keeps_the_group_it_splits() {
    for (form, head) in [
        ("grouped", grouped(80_000, &[(1_000, -1), (5_000, 4_000)])),
        ("per sample", per_sample(80 * 1024, &[(1_000, -1), (5_000, 4_000)])),
    ] {
        let (out, delay) = presented(&head);
        let want = [(4096 + 3072, 884_000_000), (4096 + 4096, 1_012_000_000)];
        assert_eq!((delay, &out[..2]), (0, &want[..]), "{form}");
    }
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
    let cut = |track: &Track| match track.entry.pcm {
        Some(_) => track.split_ticks(),
        None => track.delay_ticks(),
    };
    for (shape, head, want) in cases {
        let described = cut(&Tables::tracks_of(&head).expect("tracks")[0]);
        let reader = Mp4Reader::new(&head).expect("resolves");
        let folded = cut(&reader.tables().tracks()[0]);
        assert_eq!((described, folded), (want, want), "{shape}");
    }
}

/// `head` with an `mvex` behind its track, a fragmented movie's.
fn fragmented(head: &[u8]) -> Vec<u8> {
    let ftyp = 20;
    let mvex = boxed(b"mvex", &full(b"trex", &be32(&[1, 1, 0, 0, 0])));
    [&head[..ftyp], &boxed(b"moov", &[&head[ftyp + 8..], &mvex[..]].concat())[..]].concat()
}

/// Tables that state no sample, no time or no chunk that holds one, as a head rebuilt without its
/// tables holds them, leave the delay of trimmed PCM unknown. A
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
        ("no chunk", shape(&grouped, &frames, &empty, &[])),
        ("no chunk map", shape(&grouped, &frames, &empty, &[4096])),
    ];
    for (form, head) in cases {
        assert_eq!(Tables::tracks_of(&head).expect("tracks")[0].split_ticks(), 0, "{form}");
    }
    // the last delta goes on where the times are fewer
    for times in [times, be32(&[1, 2, 1024])] {
        let head = shape(&four, &times, &one_chunk, &[4096]);
        assert_eq!(Tables::tracks_of(&head).expect("tracks")[0].split_ticks(), 452);
        assert_eq!(
            Tables::resolve(&head, &[], Default::default()).expect("resolves").tracks()[0]
                .split_ticks(),
            452
        );
    }
    let fragments = Tables::tracks_of(&fragmented(&no_sample)).expect("tracks");
    assert_eq!(fragments[0].split_ticks(), 2500);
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

/// Priming of 2112 frames and an edit of 10 ms inside the last packet, as FFmpeg writes a very
/// short AAC file. No packet starts in the edit, it still says where the sound begins and ends.
#[test]
fn an_edit_inside_one_packet_keeps_its_start_and_its_end() {
    let entry = mp4a();
    let shape = |media: i32| {
        movie_of(&Shape {
            entry: &entry,
            stsz: &be32(&[0, 3, 30, 20, 10]),
            stts: &be32(&[1, 3, 1024]),
            stsc: &be32(&[1, 1, 3, 1]),
            chunks: &[4096],
            ctts: None,
            frames: 3072,
            edits: &[(10, media)],
        })
    };
    let reader = Mp4Reader::new(&shape(2112)).expect("resolves");
    let track = &reader.tracks()[0];
    assert_eq!((track.delay_ticks(), track.edit_refused.is_none()), (2112, true));
    assert_eq!((track.audio_end_ns, reader.samples().len()), (10_000_000, 3));
    // past the media nothing is shown
    let reader = Mp4Reader::new(&shape(4000)).expect("resolves");
    let track = &reader.tracks()[0];
    assert_eq!((track.audio_end_ns, track.edit_refused.is_none()), (0, false));
}

/// Chunks that map more frames than the sizes state play the frames both hold, the one they end
/// in split by what is left of it.
#[test]
fn pcm_plays_the_frames_its_sizes_and_its_chunks_both_hold() {
    let entry = twos();
    let groups = |stated: u32, stsc: &[u32], chunks: &[u32]| -> Vec<(u64, u32)> {
        let head = movie_of(&Shape {
            entry: &entry,
            stsz: &be32(&[1, stated]),
            stts: &be32(&[1, stated, 1]),
            stsc: &be32(stsc),
            chunks,
            ctts: None,
            frames: stated,
            edits: &[],
        });
        let reader = Mp4Reader::new(&head).expect("resolves");
        reader.samples().map(|sample| (sample.offset(), sample.size())).collect()
    };
    let one = |stated| groups(stated, &[1, 1, 2000, 1], &[4096]);
    assert_eq!(one(1000), [(4096, 1000)]);
    assert_eq!(one(1500), [(4096, 1024), (5120, 476)]);
    assert_eq!(one(2000), [(4096, 1024), (5120, 976)]);
    let many = |stated| groups(stated, &[2, 1, 2000, 1, 3, 1500, 1], &[4096, 8192, 12288, 16384]);
    assert_eq!(many(2100), [(4096, 1024), (5120, 976), (8192, 100)]);
    assert_eq!(many(4000), [(4096, 1024), (5120, 976), (8192, 1024), (9216, 976)]);
    let last = [(4096, 1024), (5120, 976), (8192, 1024), (9216, 976), (12288, 1024), (13312, 476)];
    assert_eq!(many(5500), last);
    assert_eq!(many(5600), [&last[..], &[(16384, 100)]].concat());
}

/// A QuickTime sound entry of version 1, `packet` its samples and octets a frame of it.
fn quicktime(kind: &[u8; 4], channels: u16, compression: i16, packet: [u32; 2]) -> Vec<u8> {
    let mut body = vec![0u8; 28];
    (body[7], body[9]) = (1, 1);
    body[16..18].copy_from_slice(&channels.to_be_bytes());
    body[18..20].copy_from_slice(&16u16.to_be_bytes());
    body[20..22].copy_from_slice(&compression.to_be_bytes());
    body[24..26].copy_from_slice(&8000u16.to_be_bytes());
    let [frames, octets] = packet;
    body.extend(be32(&[frames, octets / u32::from(channels), octets, 2]));
    boxed(kind, &body)
}

/// Each sample's place, size, and decode time, of 8 kHz sound of a constant
/// size `size` in chunks of so many frames.
fn packets(entry: &[u8], size: u32, delta: u32, chunks: &[(u32, u32)]) -> Vec<[i64; 3]> {
    let frames = chunks.iter().map(|chunk| chunk.1).sum();
    let rows = (1u32..).zip(chunks).flat_map(|(number, chunk)| [number, chunk.1, 1]);
    let rows: Vec<u32> = std::iter::once(chunks.len() as u32).chain(rows).collect();
    let head = movie_of(&Shape {
        entry,
        stsz: &be32(&[size, frames]),
        stts: &be32(&[1, frames, delta]),
        stsc: &be32(&rows),
        chunks: &chunks.iter().map(|chunk| chunk.0).collect::<Vec<_>>(),
        ctts: None,
        frames: frames * delta,
        edits: &[],
    });
    let tables = Tables::resolve(&head, &[], Default::default()).expect("resolves");
    let of = |sample: Sample| [sample.offset() as i64, i64::from(sample.size()), sample.dts()];
    tables.samples().map(of).collect()
}

/// Compressed sound of an old QuickTime file states a size of 1 and counts the frames it decodes
/// to. The packets are as long as the entry says, or as the codec has them.
#[test]
fn compressed_sound_of_a_size_of_one_is_read_in_its_packets() {
    let mut plain = quicktime(b"ima4", 1, 0, [0, 0]);
    plain[8 + 9] = 0;
    plain.truncate(8 + 28);
    plain[3] = 36;
    let chunks = [(8192, 1024 + 512), (20_000, 640)];
    let ima = [[8192, 544, 0], [8736, 272, 1024], [20_000, 340, 1536]];
    for (name, entry) in [
        ("version 0", plain),
        ("version 1", quicktime(b"ima4", 1, -1, [64, 34])),
        ("no packet stated", quicktime(b"ima4", 1, -1, [0, 0])),
    ] {
        assert_eq!(packets(&entry, 1, 1, &chunks), ima, "{name}");
    }
    // a packet of one octet, a size of one all the same
    let mace = quicktime(b"MAC6", 1, 0, [6, 1]);
    assert_eq!(packets(&mace, 1, 1, &[(8192, 1020 + 60)]), [[8192, 170, 0], [8362, 10, 1020]]);
    let mace = quicktime(b"MAC6", 2, 0, [6, 2]);
    assert_eq!(packets(&mace, 1, 1, &[(8192, 1020 + 60)]), [[8192, 340, 0], [8532, 20, 1020]]);
    // a packet a sample from 1024 frames on
    let mpeg = quicktime(b".mp3", 2, -1, [1152, 384]);
    assert_eq!(packets(&mpeg, 1, 1, &[(8192, 2304)]), [[8192, 384, 0], [8576, 384, 1152]]);
    // several to a sample, which lasts what all of them do
    let short = quicktime(b".mp3", 2, -1, [64, 24]);
    let head = movie_of(&Shape {
        entry: &short,
        stsz: &be32(&[1, 1280]),
        stts: &be32(&[1, 1280, 1]),
        stsc: &be32(&[1, 1, 1280, 1]),
        chunks: &[4096],
        ctts: None,
        frames: 1280,
        edits: &[],
    });
    let file = [head, vec![0; 8192]].concat();
    let mut reader = Mp4Reader::new(&file).expect("resolves");
    reader.push_bytes(&file);
    let spans: Vec<_> = std::iter::from_fn(|| reader.next_sample()).map(|one| one.span).collect();
    assert_eq!(spans, [Some(1024), Some(256)]);
    // a companded octet a channel and frame
    let companded = quicktime(b"ulaw", 2, 0, [1, 2]);
    assert_eq!(packets(&companded, 1, 1, &[(8192, 1500)]), [[8192, 2048, 0], [10_240, 952, 1024]]);
}

/// A size that is a packet's, of samples that last as long, is what it says.
#[test]
fn compressed_sound_of_real_sizes_is_a_packet_a_sample() {
    let ima = quicktime(b"ima4", 1, -2, [64, 34]);
    assert_eq!(packets(&ima, 34, 64, &[(8192, 2)]), [[8192, 34, 0], [8226, 34, 64]]);
    // the last packet of a chunk that ends inside one is not whole
    let cut = quicktime(b"ima4", 1, -1, [64, 34]);
    assert_eq!(packets(&cut, 1, 1, &[(8192, 100)]), [[8192, 34, 0]]);
}

/// 16 bit stereo, a frame of 4 octets, with other sizes a sample stated.
#[test]
fn a_size_no_pcm_frame_has_is_read_as_frames() {
    let stereo = quicktime(b"twos", 2, 0, [1, 4]);
    let whole = [[8192, 4096, 0], [12_288, 1904, 1024]];
    for size in [1, 2, 3, 4, 8] {
        assert_eq!(packets(&stereo, size, 1, &[(8192, 1500)]), whole, "a size of {size}");
    }
    // one that lasts as many ticks as it holds frames is a sample of several
    assert_eq!(packets(&stereo, 8, 2, &[(8192, 2)]), [[8192, 8, 0], [8200, 8, 2]]);
}

/// A size whose samples run a chunk into the next one is none, 16 bit stereo is read in frames
/// whatever its samples last (FFmpeg `mov_build_index`).
#[test]
fn a_pcm_size_its_chunks_have_no_room_for_is_read_as_frames() {
    let stereo = quicktime(b"twos", 2, 0, [1, 4]);
    let near = [(8192, 1500), (14_200, 100)];
    let frames = [[8192, 4096, 0], [12_288, 1904, 0], [14_200, 400, 0]];
    assert_eq!(packets(&stereo, 255, 0, &near), frames);
    // the chunk behind the last or stored ahead leaves room for any size
    let apart = [(8192, 2), (8208, 1), (4096, 1)];
    let whole = [[8192, 8, 0], [8200, 8, 2], [8208, 8, 4], [4096, 8, 6]];
    let mut got = packets(&stereo, 8, 2, &apart);
    got.sort_by_key(|sample| sample[2]);
    assert_eq!(got, whole);
}

/// Parts of a chunk listed again behind it are left out, the chunk is not cut for them. A group of
/// it is one sample for the reader, no size is wrong for holding more than one of theirs.
#[test]
fn parts_of_a_pcm_chunk_shown_again_leave_it_whole() {
    let again = [(8192, 300), (8292, 40), (8392, 40), (8472, 8)];
    // the size stated for a frame may be any
    for size in [1, 200] {
        assert_eq!(packets(&twos(), size, 1, &again), [[8192, 300, 0]], "a size of {size}");
    }
}

/// The size a table states for each frame says nothing of the octets it takes.
#[test]
fn the_bitrate_of_grouped_sound_is_that_of_its_packets() {
    let rate = |entry: &[u8], size: u32| {
        let head = movie_of(&Shape {
            entry,
            stsz: &be32(&[size, 16_000]),
            stts: &be32(&[1, 16_000, 1]),
            stsc: &be32(&[1, 1, 16_000, 1]),
            chunks: &[4096],
            ctts: None,
            frames: 16_000,
            edits: &[],
        });
        Mp4Reader::new(&head).expect("resolves").tracks()[0].bitrate
    };
    let stereo = quicktime(b"twos", 2, 0, [1, 4]);
    assert_eq!([1, 4, 9].map(|size| rate(&stereo, size)), [8000 * 32; 3]);
    assert_eq!(rate(&quicktime(b"ima4", 1, -1, [64, 34]), 1), 8000 / 64 * 34 * 8);
}

/// The sizes end inside a chunk, so the chunks state more frames than are read. Each group is of
/// the entry its chunk names all the same.
#[test]
fn pcm_cut_short_by_its_sizes_keeps_the_entry_of_each_chunk() {
    let faster = |rate: u16| {
        let mut entry = twos();
        entry[32..34].copy_from_slice(&rate.to_be_bytes());
        entry
    };
    let entries = [twos(), faster(16_000), faster(32_000)].concat();
    let rates = |stated: u32, stsc: &[u32]| {
        let mut head = movie_of(&Shape {
            entry: &entries,
            stsz: &be32(&[1, stated]),
            stts: &be32(&[1, stated, 1]),
            stsc: &be32(stsc),
            chunks: &[4096, 8192, 12_288, 16_384],
            ctts: None,
            frames: stated,
            edits: &[],
        });
        let stsd = head.windows(4).position(|name| name == b"stsd").expect("an stsd");
        head[stsd + 11] = 3;
        head.resize(20_000, 0);
        let mut reader = Mp4Reader::new(&head).expect("resolves");
        reader.push_bytes(&head);
        let mut rates = Vec::new();
        while let Some(sample) = reader.next_sample() {
            rates.push(reader.tracks()[0].entry_at(sample.entry).sample_rate / 8000);
        }
        rates
    };
    let two = [2, 1, 1000, 1, 2, 1000, 2];
    let three = [3, 1, 1000, 1, 2, 1000, 2, 4, 1500, 3];
    // chunks ahead of the first row, and a row past the last chunk
    let late = [3, 2, 1000, 1, 3, 1000, 2, 9, 1000, 3];
    for (stated, stsc, want) in [
        (4000, &two[..], &[1, 2, 2, 2][..]),
        (3500, &two, &[1, 2, 2, 2]),
        (2500, &two, &[1, 2, 2]),
        (1500, &two, &[1, 2]),
        (500, &two, &[1]),
        (4500, &three, &[1, 2, 2, 4, 4]),
        (3100, &three, &[1, 2, 2, 4]),
        (3000, &late, &[1, 2, 2]),
        (1100, &late, &[1, 2]),
    ] {
        assert_eq!(rates(stated, stsc), want, "{stated} of {stsc:?}");
    }
}
