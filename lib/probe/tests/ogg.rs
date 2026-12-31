#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_core::fetch::Need;
use profluens_probe::parts::Meta;
use profluens_probe::{Caps, Kind, OpenError, SkipWhy, Skipped, TrackKind, Want};

/// What the tunnel opener reads today, 64 KiB of head and the last 64 KiB.
fn fhs_tunnel(len: usize) -> Vec<Need> {
    let head = Need { at: 0, len: len.min(64 << 10) };
    let at = len.saturating_sub(profluens_containers::ogg::OGG_TAIL_LEN);
    vec![head, Need { at: at as u64, len: len - at }]
}

fn pages(f: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < f.len() {
        let n = profluens_containers::ogg::PageHeader::parse(&f[at..]).unwrap().len();
        out.push(f[at..at + n].to_vec());
        at += n;
    }
    out
}

#[test]
fn opens_the_tracks_from_the_head_and_the_duration_from_the_tail() {
    let f = opus_file(7, 500, 312, 0);
    let (o, log) = open_with(&f, Want::ALL, Caps::default());
    let o = o.unwrap();
    assert_eq!(log, [Need { at: 0, len: f.len() }], "the window holds the file");
    assert_eq!(o.kind, Kind::Ogg);
    assert_eq!(o.tracks.len(), 1);
    let t = &o.tracks[0];
    assert_eq!((t.id, t.stream, t.kind, t.family), (1, 7, TrackKind::Audio, "opus"));
    assert_eq!((t.channels, t.rate, t.seek_preroll_ns), (2, 48_000, 80 * MS));
    assert_eq!(o.codec_head(t), opus_head(2, 312));
    assert_eq!(o.language(t), "nor");
    assert_eq!(t.delay_ns, 6_500_000, "pre-skip 312 samples");
    assert_eq!(o.duration_ns, 500 * 20 * MS - 6_500_000);
    assert_eq!(t.duration_ns, o.duration_ns);
    assert!(t.bitrate > 0);
    assert!(f.starts_with(&o.head));
    assert!(o.has_meta(), "the comment is held");
    let &Meta::Ogg(c) = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert!(o.bytes(c).ends_with(b"LANGUAGE=nor"));
}

/// The comment packet of an Ogg FLAC stream states the speakers (RFC 9639 8.6.2 and 10.1).
#[test]
fn an_ogg_flac_comment_states_the_speakers() {
    // 48 kHz, one channel of 16 bits
    let mut streaminfo = [0u8; 34];
    streaminfo[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
    streaminfo[10..14].copy_from_slice(&[0x0B, 0xB8, 0x00, 0xF0]);
    let ident = [&b"\x7FFLAC\x01\0\0\x01fLaC\0\0\0\x22"[..], &streaminfo].concat();
    for (entry, want) in [(&b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8"[..], 0x8), (b"TITLE=0x8", 0x4)]
    {
        let mut comment = b"\x84\0\0".to_vec();
        comment.push(12 + entry.len() as u8);
        for part in [0, 1, entry.len() as u32] {
            comment.extend_from_slice(&part.to_le_bytes());
        }
        comment.extend_from_slice(entry);
        let mut w = profluens_containers::ogg::OggWriter::new(9);
        let mut file = Vec::new();
        for (packet, granule) in [(&ident, 0), (&comment, 0), (&vec![0u8; 8], 4_096)] {
            w.write_packet(&mut file, packet, granule).unwrap();
            w.flush(&mut file);
        }
        w.finish(&mut file);
        let opened = open_with(&file, Want::PLAYBACK, Caps::default()).0.unwrap();
        let track = &opened.tracks[0];
        assert_eq!((track.family, track.channels, track.layout), ("flac/ogg", 1, want));
    }
}

/// A comment past the window is read for the speakers of a FLAC stream, the first or not, where
/// it has more than two channels.
#[test]
fn a_flac_comment_past_the_window_is_read_for_its_speakers() {
    let file = |channels: u8, behind_another: bool| {
        let mut streaminfo = [0u8; 34];
        streaminfo[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
        streaminfo[10..14].copy_from_slice(&[0x0B, 0xB8, (channels - 1) << 1, 0xF0]);
        let ident = [&b"\x7FFLAC\x01\0\0\x01fLaC\0\0\0\x22"[..], &streaminfo].concat();
        let art = [&b"ART="[..], &vec![b'x'; 1 << 20]].concat();
        // four at the front and the sides, not the back
        let mask = if channels == 4 { "0x603" } else { "0x3" };
        let mask = format!("WAVEFORMATEXTENSIBLE_CHANNEL_MASK={mask}");
        let mut body = [0u32.to_le_bytes(), 2u32.to_le_bytes()].concat();
        for entry in [&art[..], mask.as_bytes()] {
            body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            body.extend_from_slice(entry);
        }
        let comment = [&[0x84][..], &(body.len() as u32).to_be_bytes()[1..], &body].concat();
        let mut other = profluens_containers::ogg::OggWriter::new(3);
        let mut flac = profluens_containers::ogg::OggWriter::new(9);
        let mut out = Vec::new();
        if behind_another {
            let head = [&b"Speex   1.2"[..], &[0; 69]].concat();
            other.write_packet(&mut out, &head, 0).unwrap();
            other.flush(&mut out);
        }
        for (packet, granule) in [(&ident, 0), (&comment, 0), (&vec![0u8; 8], 4_096)] {
            flac.write_packet(&mut out, packet, granule).unwrap();
            flac.flush(&mut out);
        }
        flac.finish(&mut out);
        out
    };
    for want in [Want::TRACKS, Want::PLAYBACK] {
        for behind_another in [false, true] {
            let (opened, _) = open_with(&file(4, behind_another), want, Caps::default());
            let opened = opened.unwrap();
            let track = opened.tracks.iter().find(|track| track.family == "flac/ogg").unwrap();
            assert_eq!((track.channels, track.layout), (4, 0x603), "behind {behind_another}");
        }
    }
    let stereo = file(2, false);
    let (opened, needs) = open_with(&stereo, Want::TRACKS, Caps::default());
    assert_eq!(opened.unwrap().tracks[0].layout, 0x3);
    let read: usize = needs.iter().map(|need| need.len).sum();
    assert!(read < 512 << 10, "{read} octets, the art is not read past");
}

#[test]
fn a_file_longer_than_the_window_reads_only_its_ends() {
    let f = opus_file(7, 6_000, 0, 0);
    let window = Caps::default().window;
    assert!(f.len() > 2 * window);
    let (o, log) = open_with(&f, Want::ALL, Caps::default());
    assert_eq!(o.unwrap().duration_ns, 6_000 * 20 * MS);
    let tail = f.len() - profluens_containers::ogg::OGG_TAIL_LEN;
    assert_eq!(
        log,
        [
            Need { at: 0, len: window },
            Need { at: tail as u64, len: profluens_containers::ogg::OGG_TAIL_LEN }
        ]
    );
    assert_eq!(log.len(), fhs_tunnel(f.len()).len());
}

#[test]
fn every_stream_has_an_id_and_a_head_that_does_not_parse_is_skipped() {
    // the identification packet on a bos page of its own, RFC 3533 section 4
    let mut w = profluens_containers::ogg::OggWriter::new(2);
    let mut vorbis = Vec::new();
    for (p, g) in
        [(&b"\x01vorbis-ident"[..], 0), (b"\x03vorbis", 0), (b"\x05vorbis", 0), (b"x", 10)]
    {
        w.write_packet(&mut vorbis, p, g).unwrap();
        w.flush(&mut vorbis);
    }
    w.finish(&mut vorbis);
    let opus = opus_file(5, 4, 0, 0);
    let (v, o) = (pages(&vorbis), pages(&opus));
    let f = [&v[..1], &o[..1], &v[1..], &o[1..]].concat().concat();
    let o = open(&f);
    assert_eq!(o.tracks.iter().map(|t| (t.id, t.stream)).collect::<Vec<_>>(), [(2, 5)]);
    assert_eq!(o.skipped, [Skipped { id: 1, family: "vorbis", why: SkipWhy::BadHead }]);
}

#[test]
fn refusals() {
    let (o, _) = open_with(b"not an ogg file", Want::ALL, Caps::default());
    assert!(matches!(o, Err(OpenError::Unknown(_))));
    let bad = profluens_containers::ogg::mux_packets(1, &[(b"OpusHead", 0)]);
    let (o, _) = open_with(&bad, Want::ALL, Caps::default());
    assert_eq!(o.err(), Some(OpenError::NoStreams));
}

/// A cover in the comment packet past the window grows the head until the packet is in, only
/// when the tags are wanted.
#[test]
fn a_comment_past_the_window_grows_the_head() {
    let mut picture = b"METADATA_BLOCK_PICTURE=".to_vec();
    picture.resize(600 << 10, b'A');
    let tags = opus_tags(&[b"TITLE=Big", &picture]);
    let f = opus_file_tagged(9, 6_000, 0, 0, &tags);
    let window = Caps::default().window;
    let (o, log) = open_with(&f, Want::ALL, Caps::default());
    let o = o.unwrap();
    let &Meta::Ogg(c) = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert_eq!(o.bytes(c).len(), tags.len() - 8, "the body behind OpusTags");
    assert_eq!(o.title(&o.tracks[0]), "Big");
    let grown: Vec<_> = log.iter().map(|n| (n.at, n.len)).collect();
    let w = window as u64;
    assert_eq!(grown[..3], [(0, window), (w, window), (2 * w, 2 * window)], "{grown:?}");
    assert_eq!(o.head.len(), 4 * window);
    assert_eq!(o.duration_ns, 6_000 * 20 * MS);
    let (o, log) = open_with(&f, Want { index: true, ..Want::TRACKS }, Caps::default());
    let o = o.unwrap();
    assert_eq!(log.len(), 2, "the window and the tail, {log:?}");
    assert_eq!((o.meta().parts(), o.title(&o.tracks[0])), (&Meta::None, ""));

    // Under Want::PLAYBACK, Ogg comment growth uses max_tags alone, not max_picture.
    let playback_caps =
        Caps { window: 4096, max_tags: 4096, max_picture: 2 << 20, ..Caps::default() };
    let (opened_pb, _) = open_with(&f, Want::PLAYBACK, playback_caps);
    let opened_pb = opened_pb.unwrap();
    assert!(!opened_pb.has_meta());
    assert!(
        opened_pb.head.len() <= playback_caps.window + playback_caps.max_tags as usize,
        "playback must not use max_picture budget, head len {}",
        opened_pb.head.len()
    );
    let small_tags = opus_tags(&[b"CHAPTER001=00:00:00.000", b"CHAPTER001NAME=Start"]);
    let small_ogg = opus_file_tagged(9, 100, 0, 0, &small_tags);
    let (opened_small, _) = open_with(&small_ogg, Want::PLAYBACK, Caps::default());
    let opened_small = opened_small.unwrap();
    assert!(!opened_small.has_meta());
    assert!(matches!(opened_small.chapters().parts(), profluens_probe::parts::Chapters::Ogg(_)));
}

/// A Vorbis stream's head is its three header packets Xiph laced, the Matroska CodecPrivate.
#[test]
fn a_vorbis_head_laces_its_three_headers() {
    let o = open(&fixture("fixtures/out/ogg_vorbis.ogg"));
    let t = &o.tracks[0];
    assert_eq!(t.family, "vorbis");
    let h = o.codec_head(t);
    assert_eq!(h[0], 2);
    let mut at = 1;
    let mut lens = [0usize; 2];
    for l in &mut lens {
        while h[at] == 255 {
            *l += 255;
            at += 1;
        }
        *l += usize::from(h[at]);
        at += 1;
    }
    let (id, rest) = h[at..].split_at(lens[0]);
    let (comment, setup) = rest.split_at(lens[1]);
    for (p, k) in [(id, 1u8), (comment, 3), (setup, 5)] {
        assert_eq!((p[0], &p[1..7]), (k, &b"vorbis"[..]));
    }
    assert!(t.channels > 0 && t.rate > 0, "from the identification header");
}

#[test]
fn opus_fixtures() {
    let o = open(&own("tone.opus"));
    let t = &o.tracks[0];
    assert_eq!((t.family, t.channels, t.rate), ("opus", 2, 48_000));
    // the last granule less the pre-skip
    assert!((o.duration_ns as i64 - 4_000_000_000).abs() < MS as i64, "{}", o.duration_ns);
    let o = open(&fixture("plugins/containers/tests/fixtures/ogg/celt-fb-stereo-128kbps.opus"));
    assert!((o.duration_ns as i64 - 1_500_000_000).abs() < MS as i64, "{}", o.duration_ns);
}

/// A bos page behind a data packet starts a chained link, its streams are not the file's.
#[test]
fn a_chained_link_is_not_a_track() {
    let f = [opus_file(1, 20, 0, 0), opus_file(2, 20, 0, 0)].concat();
    let o = open(&f);
    assert_eq!(o.tracks.iter().map(|t| t.stream).collect::<Vec<_>>(), [1]);
}

/// A Theora stream states its picture size and frame rate (Theora I section 6.2), a head that
/// does not parse is skipped.
#[test]
fn a_theora_track_has_its_picture_size_and_frame_duration() {
    let mut ident = b"\x80theora\x03\x02\x01\0\x0a\0\x08\0\0\xa0\0\0\x78\0\0".to_vec();
    ident.extend_from_slice(&30_000u32.to_be_bytes());
    ident.extend_from_slice(&1_001u32.to_be_bytes());
    ident.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 6 << 5]);
    let file = |ident: &[u8]| {
        let mut w = profluens_containers::ogg::OggWriter::new(3);
        let mut f = Vec::new();
        for (p, g) in [(ident, 0), (b"\x81theora", 0), (b"\x82theora", 0), (b"\x30", 1 << 6)] {
            w.write_packet(&mut f, p, g).unwrap();
            w.flush(&mut f);
        }
        w.finish(&mut f);
        f
    };
    let o = open(&file(&ident));
    let t = &o.tracks[0];
    assert_eq!((t.kind, t.family, t.width, t.height), (TrackKind::Video, "theora", 160, 120));
    assert_eq!(t.frame_ns, 33_366_666, "30000/1001");
    assert_eq!((t.duration_ns, o.duration_ns), (33_366_666, 33_366_666), "one frame, the last");
    ident[26..30].fill(0);
    let (o, _) = open_with(&file(&ident), Want::ALL, Caps::default());
    assert!(o.is_err_and(|e| matches!(e, OpenError::NoStreams)), "a zero frame rate");
}

/// A Theora stream with a 5 MiB comment packet still reads all three mandatory headers under
/// Want::TRACKS and Want::PLAYBACK using the full header budget.
#[test]
fn large_theora_comment_keeps_all_three_headers_under_tracks_and_playback() {
    let mut ident = b"\x80theora\x03\x02\x01\0\x0a\0\x08\0\0\xa0\0\0\x78\0\0".to_vec();
    ident.extend_from_slice(&30_000u32.to_be_bytes());
    ident.extend_from_slice(&1_001u32.to_be_bytes());
    ident.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 6 << 5]);

    let mut big_comment = b"\x81theora".to_vec();
    big_comment.extend_from_slice(&4u32.to_le_bytes());
    big_comment.extend_from_slice(b"test");
    big_comment.extend_from_slice(&1u32.to_le_bytes());
    let mut field = b"METADATA_BLOCK_PICTURE=".to_vec();
    field.resize(5 << 20, b'A');
    big_comment.extend_from_slice(&(field.len() as u32).to_le_bytes());
    big_comment.extend_from_slice(&field);

    let mut writer = profluens_containers::ogg::OggWriter::new(3);
    let mut file = Vec::new();
    for (packet, granule) in [
        (&ident[..], 0),
        (&big_comment[..], 0),
        (&b"\x82theora-setup"[..], 0),
        (&b"\x30"[..], 1 << 6),
    ] {
        writer.write_packet(&mut file, packet, granule).unwrap();
        writer.flush(&mut file);
    }
    writer.finish(&mut file);

    let all_head = open_with(&file, Want::ALL, Caps::default()).0.unwrap();
    let expected_head = all_head.codec_head(&all_head.tracks[0]).to_vec();
    assert_eq!(expected_head[0], 2, "Xiph-laced three-packet header");
    assert!(expected_head.len() > ident.len());

    for want in [Want::TRACKS, Want::PLAYBACK] {
        let (opened, _) = open_with(&file, want, Caps::default());
        let opened = opened.unwrap();
        assert!(!opened.has_meta(), "{want:?}");
        assert_eq!(
            opened.codec_head(&opened.tracks[0]),
            expected_head.as_slice(),
            "{want:?} must keep all three Theora headers"
        );
    }
}

/// Speex and Theora are timed by their last granule, the longest stream the file's duration.
#[test]
fn speex_and_theora_fixtures_are_timed() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/out");
    let want = [("ogg_speex.spx", 1_991_062_500), ("ogg_theora_speex.ogv", 2_000_000_000)];
    for (name, ns) in want {
        let Ok(f) = std::fs::read(root.join(name)) else {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI set but generated fixture {name} is missing, run cargo xtask fixtures"
            );
            eprintln!("{name} not generated, skipped");
            continue;
        };
        let o = open(&f);
        assert_eq!(o.duration_ns, ns, "{name}");
        assert!(o.tracks.iter().all(|t| t.duration_ns > 0), "{name}: {:?}", o.tracks);
    }
}

/// Bos pages past 256 streams, or of a serial already held, are no tracks, and every kept stream
/// is timed by its own last page.
#[test]
fn an_ogg_open_keeps_at_most_256_streams_and_one_per_serial() {
    let head = opus_head(2, 0);
    let mut file = Vec::new();
    for serial in (1000..1300).chain([1000]) {
        profluens_containers::ogg::write_page(
            &mut file,
            0x02,
            0,
            serial,
            0,
            &[head.len() as u8],
            &head,
        );
    }
    for (serial, secs) in [(1000, 2), (1255, 3), (1299, 9)] {
        profluens_containers::ogg::write_page(
            &mut file,
            0,
            secs * 48_000,
            serial,
            1,
            &[1],
            &[0x08],
        );
    }
    let opened = open(&file);
    assert_eq!(opened.tracks.len(), 256);
    let streams: Vec<u32> = opened.tracks.iter().map(|track| track.stream).collect();
    assert_eq!(streams, (1000..1256).collect::<Vec<_>>());
    assert_eq!(opened.tracks[0].duration_ns, 2_000 * MS);
    assert_eq!(opened.tracks[255].duration_ns, 3_000 * MS);
    assert!(opened.tracks[1..255].iter().all(|track| track.duration_ns == 0));
    assert_eq!(opened.duration_ns, 3_000 * MS, "the stream past the cap is not timed");
}
