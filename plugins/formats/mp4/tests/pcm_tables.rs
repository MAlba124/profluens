//! Uncompressed audio sample tables that a hostile or unusual file declares.

// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::time::Duration;

use pf_mp4::Mp4Reader;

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
    let stbl = [
        full(b"stsd", &[&be32(&[1])[..], &twos()].concat()),
        full(b"stts", stts),
        full(b"stsz", stsz),
        full(b"stsc", stsc),
        full(b"stco", &be32(&[1, offset])),
    ]
    .concat();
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
