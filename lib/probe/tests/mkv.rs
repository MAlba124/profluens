#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_containers::mkv::CuesAt;
use profluens_containers::mkv::walk::MetaAt;
use profluens_core::fetch::Need;
use profluens_probe::parts::{Index, Meta};
use profluens_probe::sniff::head::{MkvHeadAt, MkvHeadError};
use profluens_probe::{Caps, Crop, Kind, OpenError, Opened, TrackKind, Want};

/// What the tunnel opener reads today, the head a top level element head at a time, the Cues and
/// the Tags with the attached pictures, each through its own machine.
fn fhs_tunnel(bytes: &[u8]) -> Vec<Need> {
    let mut log = Vec::new();
    let h = reads(&mut MkvHeadAt::new(64 << 20), bytes, &mut log).unwrap();
    reads(&mut CuesAt::new(&h.head, 32 << 20), bytes, &mut log);
    reads(&mut MetaAt::new(&h.head, 4 << 20, 16 << 20, 32 << 20), bytes, &mut log);
    log
}

/// The HLS source, the sniff prefix, the head under 8 MB and the Cues.
fn fhs_hls(bytes: &[u8]) -> Vec<Need> {
    let mut log = vec![Need { at: 0, len: profluens_probe::sniff::PREFIX_LEN }];
    let h = reads(&mut MkvHeadAt::new(8 << 20), bytes, &mut log).unwrap();
    reads(&mut CuesAt::new(&h.head, 32 << 20), bytes, &mut log);
    log
}

fn cues(o: &Opened) -> (u64, Vec<(u64, u64)>, Option<u64>) {
    let Index::Mkv(p) = o.index().parts() else { panic!("{:?}", o.index()) };
    let video = p.cues.iter().filter(|c| c.track == 1).map(|c| (c.time_ns, c.byte)).collect();
    (p.first_cluster, video, p.cued_at)
}

/// A file the window holds whole is one read, the tracks, the Cues and the meta all from it.
#[test]
fn a_file_the_window_holds_is_one_read() {
    let f = mkv_with(MkvParts { secs: 4, tags: true, pad: 0, front: false });
    assert!(f.bytes.len() < Caps::default().window);
    let (o, log) = open_with(&f.bytes, Want::ALL, Caps::default());
    let o = o.unwrap();
    assert_eq!(log, [Need { at: 0, len: f.bytes.len() }]);
    assert_eq!((o.kind, o.len), (Kind::Mkv, f.bytes.len() as u64));
    assert_eq!(
        &o.head[..],
        &f.bytes[..f.clusters[0] as usize],
        "the bytes before the first Cluster"
    );
    let (first, video, at) = cues(&o);
    assert_eq!(first, f.clusters[0]);
    let want: Vec<_> =
        f.clusters.iter().enumerate().map(|(c, &b)| (c as u64 * 1000 * MS, b)).collect();
    assert_eq!((video, at), (want, Some(f.cues_at)));
    assert_eq!(o.cue_before(1, 2500 * MS), Some(f.clusters[2]));
    assert_eq!(o.cue_before(1, 0), Some(f.clusters[0]));
    assert_eq!(o.cue_before(9, 1500 * MS), Some(f.clusters[1]), "a track without cues takes all");
    assert_eq!(o.tracks.len(), 3);
    let v = &o.tracks[0];
    assert_eq!(
        (v.id, v.kind, v.family, v.width, v.height),
        (1, TrackKind::Video, "h264/annexb", 640, 360)
    );
    assert_eq!((v.nal_length, v.frame_ns, v.depth, v.par), (4, 40 * MS, 8, (1, 1)));
    assert_eq!(o.codec_head(v), [&[0, 0, 0, 1][..], &SPS, &[0, 0, 0, 1], &PPS].concat());
    let a = &o.tracks[1];
    // no SamplingFrequency element, its default
    assert_eq!((a.kind, a.family, a.channels, a.rate), (TrackKind::Audio, "opus", 2, 8_000));
    assert_eq!((a.delay_ns, a.seek_preroll_ns), (MKV_DELAY_NS, 80 * MS));
    assert_eq!(o.codec_head(a), opus_head(2, 312));
    assert_eq!((o.language(a), o.language(&o.tracks[2])), ("eng", "nor"));
    // the statistics tags behind the Cues name tracks 1 and 2 by their uids
    assert_eq!((v.bitrate, a.bitrate, o.tracks[2].bitrate), (2_500_000, 96_000, 0));
    let Meta::Mkv(m) = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert!(m.error.is_none() && m.pictures.is_empty());
    assert_eq!(m.tags.len() as u64, f.bytes.len() as u64 - f.tags_at.unwrap());
    assert!(o.skipped.is_empty());
}

fn big(tags: bool) -> SynthMkv {
    let f = mkv_with(MkvParts { secs: 40, tags, pad: 2000, front: false });
    assert!(f.bytes.len() > 4 * Caps::default().window);
    f
}

/// A head in the window and Cues and Tags at the end are two reads, where the tunnel opener read
/// every top level element head, the head, the Cues and the Tags apart.
#[test]
fn the_cues_and_tags_at_the_end_are_one_read() {
    let f = big(true);
    let (o, log) = open_with(&f.bytes, Want::ALL, Caps::default());
    let o = o.unwrap();
    let len = f.bytes.len() as u64;
    let tail = Need { at: f.cues_at, len: (len - f.cues_at) as usize };
    assert_eq!(log, [Need { at: 0, len: Caps::default().window }, tail]);
    let today = fhs_tunnel(&f.bytes);
    assert!(today.len() >= 9, "{today:?}");
    assert_eq!(cues(&o).1.len(), 40);
    assert_eq!(cues(&o).2, Some(f.cues_at));
    assert_eq!(o.tracks[0].bitrate, 2_500_000);
    let Meta::Mkv(m) = o.meta().parts() else { panic!() };
    assert!(!m.tags.is_empty());
    // without the meta the same, the Cues alone at the end
    let (_, log) = open_with(&f.bytes, Want { index: true, ..Want::TRACKS }, Caps::default());
    assert_eq!(log, [Need { at: 0, len: Caps::default().window }, tail]);
    assert!(log.len() <= fhs_hls(&f.bytes).len());
    let (o, log) = open_with(&f.bytes, Want::TRACKS, Caps::default());
    assert_eq!(log.len(), 1, "the tracks alone are the window");
    assert!(matches!(o.unwrap().index().parts(), Index::Mkv(p) if p.cued_at.is_none()));
}

/// Cues past the tail cap are read by their own machine, its head then its body.
#[test]
fn cues_past_the_tail_cap_are_read_apart() {
    let f = big(false);
    let caps = Caps { max_tail: 64, ..Caps::default() };
    let (o, log) = open_with(&f.bytes, Want::ALL, caps);
    let o = o.unwrap();
    let cue_len = f.bytes.len() - f.cues_at as usize;
    let window = Need { at: 0, len: caps.window };
    assert_eq!(
        log,
        [window, Need { at: f.cues_at, len: 12 }, Need { at: f.cues_at, len: cue_len }]
    );
    assert_eq!(cues(&o).1.len(), 40);
    assert!(log.len() < fhs_tunnel(&f.bytes).len());
}

/// A window short of the head reads the element heads past it and the rest of the head, never
/// the bytes it holds again.
#[test]
fn a_head_past_the_window_reads_only_past_it() {
    let f = big(true);
    let caps = Caps { window: 100, ..Caps::default() };
    let (o, log) = open_with(&f.bytes, Want::ALL, caps);
    let o = o.unwrap();
    assert_eq!(&o.head[..], &f.bytes[..f.clusters[0] as usize]);
    assert_eq!(log[0], Need { at: 0, len: 100 });
    let head_reads: Vec<_> = log[1..].iter().filter(|n| n.at < f.clusters[0]).collect();
    assert!(head_reads.iter().all(|n| n.at >= 100), "{log:?}");
    assert!(log.len() <= fhs_tunnel(&f.bytes).len(), "{log:?}");
    assert_eq!(o.tracks.len(), 3);
}

#[test]
fn refusals() {
    let (o, log) = open_with(b"not a matroska file", Want::ALL, Caps::default());
    assert!(matches!(o, Err(OpenError::Unknown(_))), "{o:?}");
    assert_eq!(log.len(), 1);
    let f = mkv_file(1);
    let (o, _) = open_with(&f.bytes[..200], Want::ALL, Caps::default());
    assert!(o.is_err(), "a file cut in the head");
    let (o, _) = open_with(&[], Want::ALL, Caps::default());
    assert!(matches!(o, Err(OpenError::Unknown(_))));
}

#[test]
fn a_cues_position_past_u64_is_no_index() {
    let mut f = mkv_file(2).bytes;
    let mut pos = vec![0x53, 0xAC, 0x01, 0, 0, 0, 0, 0, 0, 0x08];
    pos.extend(u64::MAX.to_be_bytes());
    patch_last(&mut f, &[0x53, 0xAC, 0x01, 0, 0, 0, 0, 0, 0, 0x08], &pos);
    let o = open(&f);
    assert_eq!(cues(&o).1, []);
    assert_eq!(cues(&o).2, None);
}

#[test]
fn huge_cues_are_not_read() {
    for window in [256 << 10, 64] {
        let mut f = mkv_file(2).bytes;
        patch_last(
            &mut f,
            &[0x1C, 0x53, 0xBB, 0x6B, 0x01],
            &[0x1C, 0x53, 0xBB, 0x6B, 0x01, 0x10, 0, 0, 0, 0, 0, 0],
        );
        let caps = Caps { window, max_tail: 0, ..Caps::default() };
        let (o, log) = open_with(&f, Want::ALL, caps);
        let o = o.unwrap();
        assert_eq!(cues(&o).1, []);
        assert!(log.iter().all(|n| n.len <= f.len()), "nothing of the 2^52 bytes asked: {log:?}");
    }
}

#[test]
fn a_head_past_the_cap_is_refused_before_it_is_read() {
    let mut f = el(&EBML_ID, &el(&[0x42, 0x82], b"matroska"));
    f.extend(SEGMENT_UNKNOWN);
    // Attachments of 2^40 bytes, the Cluster behind them
    f.extend([0x19, 0x41, 0xA4, 0x69, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let (o, log) = open_with(&f, Want::ALL, Caps::default());
    assert!(matches!(o, Err(OpenError::MkvHead(MkvHeadError::TooLarge { .. }))), "{o:?}");
    assert!(log.iter().all(|n| n.at < f.len() as u64), "{log:?}");
    let mut f = el(&EBML_ID, &el(&[0x42, 0x82], b"matroska"));
    f.extend(SEGMENT_UNKNOWN);
    for _ in 0..5000 {
        f.extend([0x12, 0x54, 0xC3, 0x67, 0x80]);
    }
    let (o, _) = open_with(&f, Want::ALL, Caps::default());
    assert!(matches!(o, Err(OpenError::MkvHead(MkvHeadError::TooMany { .. }))), "{o:?}");
}

/// Attachments behind Tracks end the head under any cap, the first Cluster found behind them.
#[test]
fn attachments_end_the_head_under_any_cap() {
    let f = mkv_file(2);
    let cut = f.clusters[0] as usize;
    let size: u64 = 9 << 20;
    let mut att = vec![0x19, 0x41, 0xA4, 0x69, 0x01];
    att.extend_from_slice(&size.to_be_bytes()[1..]);
    let rest_at = (cut + att.len()) as u64 + size;
    let mut file = f.bytes[..cut].to_vec();
    file.extend_from_slice(&att);
    file.resize(rest_at as usize, 0);
    file.extend_from_slice(&f.bytes[cut..]);
    for caps in [Caps { max_head: 8 << 20, ..Caps::default() }, Caps::default()] {
        let o = open_with(&file, Want::TRACKS, caps).0.unwrap();
        assert_eq!((o.head.len(), cues(&o).0), (cut, rest_at), "{caps:?}");
    }
}

/// An Attachments element of a cover of `cover` bytes and a font of `font`.
fn attachments(cover: usize, font: usize) -> Vec<u8> {
    let file = |name: &str, mime: &str, uid: u64, len: usize| {
        let mut b = el(&[0x46, 0x6E], name.as_bytes());
        b.extend(el(&[0x46, 0x60], mime.as_bytes()));
        b.extend(el(&[0x46, 0x5C], &vec![7; len]));
        b.extend(uel(&[0x46, 0xAE], uid));
        el(&[0x61, 0xA7], &b)
    };
    let mut body = file("font.ttf", "application/x-truetype-font", 1, font);
    body.extend(file("cover.jpg", "image/jpeg", 2, cover));
    el(&[0x19, 0x41, 0xA4, 0x69], &body)
}

/// A cover beside a font before the first Cluster, held by the window or past it. The head ends
/// before them and the cover is read where the walk passed it, the SeekHead names neither.
#[test]
fn attachments_in_front_are_read_past_the_head() {
    for (cover, font) in [(2 << 10, 8 << 10), (1 << 20, 4 << 20)] {
        let f = mkv_file(2);
        let cut = f.clusters[0] as usize;
        let att = attachments(cover, font);
        let mut file = f.bytes[..cut].to_vec();
        file.extend_from_slice(&att);
        file.extend_from_slice(&f.bytes[cut..]);
        let (o, log) = open_with(&file, Want::ALL, Caps::default());
        let o = o.unwrap();
        assert_eq!(o.head.len(), cut, "the head ends at the Attachments, {cover}");
        assert_eq!(cues(&o).0, (cut + att.len()) as u64, "the Cluster behind them");
        let Meta::Mkv(m) = o.meta().parts() else { panic!("{:?}", o.meta()) };
        assert!(m.error.is_none(), "{:?}", m.error);
        assert_eq!(m.pictures.len(), 1, "the cover, not the font");
        assert_eq!(m.pictures[0].data.len(), cover);
        let past_window = file.len() > Caps::default().window;
        let font_read = log.iter().any(|n| n.len >= font);
        assert!(!(past_window && font_read), "the font is never read, {log:?}");
        let window = Caps::default().window as u64;
        let again = log[1..].iter().any(|n| n.at < window);
        assert!(!again, "what the window holds past the head is not read again, {log:?}");
    }
}

/// Tags behind the Attachments in front that the SeekHead leaves out, as the head held them
/// whole before it ended at the Attachments.
#[test]
fn tags_behind_attachments_the_seek_head_leaves_out_are_read() {
    let f = mkv_file(2);
    let cut = f.clusters[0] as usize;
    let mut file = f.bytes[..cut].to_vec();
    file.extend(attachments(2 << 10, 8 << 10));
    file.extend(tags_el(&[(102, "BPS", "96000")]));
    file.extend_from_slice(&f.bytes[cut..]);
    // the window holding the head walk, then the element heads read past a small one
    for caps in [Caps::default(), Caps { window: 4096, ..Caps::default() }] {
        let o = open_with(&file, Want::ALL, caps).0.unwrap();
        let Meta::Mkv(m) = o.meta().parts() else { panic!("{:?}", o.meta()) };
        assert_eq!(m.pictures.len(), 1, "the cover, {caps:?}");
        assert!(!m.tags.is_empty(), "the Tags behind the Attachments, {caps:?}");
        assert_eq!(o.tracks[1].bitrate, 96_000, "{caps:?}");
    }
}

/// Fonts attached past the head cap behind Tracks. The head stops before the Attachments, the
/// first Cluster is found behind them, the fonts are never read.
#[test]
fn attachments_past_the_cap_end_the_head_before_them() {
    let f = mkv_file(2);
    let cut = f.clusters[0] as usize;
    let size: u64 = 80 << 20;
    let mut att = vec![0x19, 0x41, 0xA4, 0x69, 0x01];
    att.extend_from_slice(&size.to_be_bytes()[1..]);
    let body_at = (cut + att.len()) as u64;
    let rest_at = body_at + size;
    let mut file = Vec::with_capacity(rest_at as usize + f.bytes.len() - cut);
    file.extend_from_slice(&f.bytes[..cut]);
    file.extend_from_slice(&att);
    file.resize(rest_at as usize, 0);
    file.extend_from_slice(&f.bytes[cut..]);
    let (o, log) = open_with(&file, Want::ALL, Caps::default());
    let o = o.unwrap();
    let window = Caps::default().window as u64;
    let fonts =
        |n: &Need| n.at + n.len as u64 > window.max(body_at) && n.at < rest_at && n.len > 12;
    assert!(!log.iter().any(fonts), "the fonts left unread: {log:?}");
    assert_eq!(&o.head[..], &f.bytes[..cut], "the head ends where the Attachments start");
    assert_eq!(cues(&o).0, rest_at);
    assert_eq!(o.tracks.len(), 3);
    assert!(log.len() <= fhs_tunnel(&file).len(), "{log:?}");
}

/// A release's tags at the end and a cover beside a font in the head, the cover kept and the
/// font left, in fewer reads than the tunnel's three machines.
#[test]
fn a_tagged_release_reads_its_meta_with_its_head() {
    let b = own("tagged.mkv");
    let (o, log) = open_with(&b, Want::ALL, Caps::default());
    let o = o.unwrap();
    let Meta::Mkv(m) = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert!(m.error.is_none());
    assert!(!m.tags.is_empty());
    assert_eq!(m.pictures.len(), 1, "the cover, not the font");
    assert!(m.pictures[0].media_type.starts_with("image/"));
    assert_eq!(log.len(), 1, "the window holds the file");
    let caps = Caps { window: 4096, ..Caps::default() };
    let (small, log) = open_with(&b, Want::ALL, caps);
    let small = small.unwrap();
    assert_eq!(small.meta().parts(), o.meta().parts());
    assert_eq!(small.tracks, o.tracks);
    assert!(log.len() <= fhs_tunnel(&b).len(), "{log:?} against {:?}", fhs_tunnel(&b));
    let a = &o.tracks[0];
    assert_eq!((a.family, a.channels, a.rate), ("ac3", 3, 48_000));
    assert_eq!(o.duration_ns, 1_000 * MS);
}

/// An Opus WebM, its CodecDelay and SeekPreRoll as stated.
#[test]
fn a_webm_opus_track() {
    let o = open(&own("tone.webm"));
    assert_eq!(o.tracks.len(), 1);
    let t = &o.tracks[0];
    assert_eq!((t.family, t.channels, t.rate, t.kind), ("opus", 2, 48_000, TrackKind::Audio));
    assert!(t.seek_preroll_ns > 0 && t.delay_ns > 0, "{t:?}");
    assert!(
        (o.duration_ns as i64 - 12_008 * MS as i64).abs() < 10 * MS as i64,
        "{}",
        o.duration_ns
    );
}

/// An avcC whose NAL lengths are 2 octets is described with them, the tunnel leaves it out.
#[test]
fn a_two_octet_nal_length_is_stated() {
    let f = mkv_file(1);
    let mut b = f.bytes.clone();
    // lengthSizeMinusOne in the avcC's fifth octet
    let rec = avcc(&SPS, &PPS);
    let at = b.windows(rec.len()).position(|w| w == rec).unwrap();
    b[at + 4] = 0xFD;
    let o = open(&b);
    assert_eq!(o.tracks[0].nal_length, 2);
    // one that does not parse leaves the parameter sets in band, the demuxer plays it so
    let mut b = f.bytes.clone();
    b[at] = 9;
    let o = open(&b);
    assert_eq!((o.tracks.len(), &o.skipped[..]), (3, &[][..]));
    let broken = &o.tracks[0];
    assert_eq!((broken.id, broken.family, broken.nal_length), (1, "h264/annexb", 4));
    assert!(o.codec_head(broken).is_empty());
}

/// H.264 by a BITMAPINFOHEADER alone, as mencoder writes it, and with its parameter sets in Annex
/// B behind the header or as the CodecPrivate, is described as the demuxer plays it.
#[test]
fn an_h264_track_without_a_record_is_described() {
    let sets = [&[0, 0, 0, 1][..], &SPS, &[0, 0, 0, 1], &PPS].concat();
    let vfw = |sets: &[u8]| {
        let mut header = vec![0u8; 40];
        header[0] = 40;
        header[16..20].copy_from_slice(b"H264");
        header.extend_from_slice(sets);
        header
    };
    let cases = [
        ("V_MS/VFW/FOURCC", vfw(&[]), &[][..], 4),
        ("V_MS/VFW/FOURCC", vfw(&sets), &sets[..], 0),
        ("V_MPEG4/ISO/AVC", sets.clone(), &sets[..], 0),
        ("V_MPEG4/ISO/AVC", Vec::new(), &[][..], 4),
    ];
    for (codec, private, head, nal_length) in cases {
        let entry = [
            uel(&[0xD7], 1),
            uel(&[0x83], 1),
            el(&[0x86], codec.as_bytes()),
            el(&[0x63, 0xA2], &private),
            el(&[0xE0], &[uel(&[0xB0], 128), uel(&[0xBA], 96)].concat()),
        ];
        let tracks = el(&[0x16, 0x54, 0xAE, 0x6B], &el(&[0xAE], &entry.concat()));
        let info = el(&[0x15, 0x49, 0xA9, 0x66], &uel(&[0x2A, 0xD7, 0xB1], 1_000_000));
        let cluster = el(
            &[0x1F, 0x43, 0xB6, 0x75],
            &[uel(&[0xE7], 0), block(1, 0, 0x80, &avc_frame(&SPS))].concat(),
        );
        let ebml = el(&[0x1A, 0x45, 0xDF, 0xA3], &el(&[0x42, 0x82], b"matroska"));
        let segment = el(&[0x18, 0x53, 0x80, 0x67], &[info, tracks, cluster].concat());
        let o = open(&[ebml, segment].concat());
        assert!(o.skipped.is_empty(), "{codec} {:?}", o.skipped);
        let t = &o.tracks[0];
        assert_eq!((t.family, t.nal_length), ("h264/annexb", nal_length), "{codec}");
        assert_eq!(o.codec_head(t), head, "{codec}");
    }
}

/// Cues ahead of the Clusters are in the head, read with it and never again, whether the window
/// holds them or the head machine read past it.
#[test]
fn cues_in_the_head_are_not_read_again() {
    let f = mkv_with(MkvParts { secs: 40, tags: false, pad: 2000, front: true });
    assert!(f.cues_at < f.clusters[0]);
    for window in [256 << 10, (f.cues_at + 20) as usize] {
        let caps = Caps { window, ..Caps::default() };
        // the first Cluster's read for HDR10+ is past the head
        let want = Want { hdr10plus: false, ..Want::ALL };
        let (o, log) = open_with(&f.bytes, want, caps);
        let o = o.unwrap();
        assert_eq!(cues(&o).1.len(), 40, "window {window}");
        assert_eq!(cues(&o).2, Some(f.cues_at));
        assert_eq!(&o.head[..], &f.bytes[..f.clusters[0] as usize]);
        // the last read is the first Cluster's Timestamp, for the start of the film
        let past = &log[1..log.len() - usize::from(window < 256 << 10)];
        assert!(past.iter().all(|n| n.at + n.len as u64 <= f.clusters[0] + 12), "{log:?}");
        assert!(log.last().is_some_and(|n| n.len <= 4 << 10 || window == 256 << 10), "{log:?}");
        let again = log.iter().filter(|n| n.at < window as u64).count();
        assert_eq!(again, 1, "the window alone touches its bytes, {log:?}");
    }
}

/// The ASC states the channels where the track has those of the mono core or none, a program config
/// element leaves the track's.
#[test]
fn an_aac_track_has_the_channels_its_config_decodes_to() {
    use profluens_containers::mkv::{MatroskaWriter, TrackConfig};

    let opened = |asc: &[u8], channels| {
        let track = TrackConfig::audio(1, "A_AAC", asc.to_vec(), 24_000.0, channels, 0);
        let mut w = MatroskaWriter::new(vec![track]);
        let mut file = Vec::new();
        w.write_header(&mut file).unwrap();
        w.write_frame(&mut file, 1, 0, &[1u8; 32], true).unwrap();
        w.finalize(&mut file);
        let opened = open_with(&file, Want::ALL, Caps::default()).0.unwrap();
        (opened.tracks[0].channels, opened.tracks[0].layout)
    };
    // object type 29, a mono core whose parametric stereo decodes to two
    assert_eq!(opened(&[0xEB, 0x09, 0x88, 0x00], 1), (2, 0x3), "HE-AAC v2");
    // AAC LC of one channel at 24 kHz, as a remux of ADTS has it
    assert_eq!(opened(&[0x13, 0x08], 2), (2, 0), "HE-AAC v2 only the track tells");
    assert_eq!(opened(&[0x13, 0x08], 1), (1, 0x4), "mono");
    // AAC LC of 6 channels
    assert_eq!(opened(&[0x11, 0xB0], 1), (6, 0x3F));
    assert_eq!(opened(&[0x11, 0x80], 4), (4, 0), "a program config element");
}

/// HE-AAC stated at its 24 kHz core by the track, the ASC signals SBR at 48 kHz explicitly.
#[test]
fn an_he_aac_track_is_described_at_its_output_rate() {
    // object type 5, core at index 6, stereo, SBR at index 3, then AAC LC
    let asc = vec![0x2B, 0x11, 0x88, 0x00];
    let parsed = profluens_codec_parsers::asc::parse(&asc).unwrap();
    assert_eq!((parsed.rate, parsed.out_rate, parsed.sbr), (24_000, 48_000, true));
    let track = profluens_containers::mkv::TrackConfig::audio(1, "A_AAC", asc, 24_000.0, 2, 0);
    let mut w = profluens_containers::mkv::MatroskaWriter::new(vec![track]);
    let mut file = Vec::new();
    w.write_header(&mut file).unwrap();
    for i in 0..20u64 {
        w.write_frame(&mut file, 1, i * 42_666_666, &[0x21, 0x10, i as u8], true).unwrap();
    }
    w.finalize(&mut file);
    let o = open(&file);
    let t = o.tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap();
    assert_eq!((t.family, t.rate, t.channels), ("aac", 48_000, 2));
}

fn synth_mkv_extras_elements() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    use profluens_containers::mkv::ebml::id;

    let chap_display = el(
        id::CHAPTER_DISPLAY,
        &[el(id::CHAP_STRING, b"Inline"), el(id::CHAP_LANGUAGE, b"eng")].concat(),
    );
    let chapters_el = el(
        id::CHAPTERS,
        &el(
            id::EDITION_ENTRY,
            &[
                el(
                    id::CHAPTER_ATOM,
                    &[uel(id::CHAPTER_UID, 1001), uel(id::CHAPTER_TIME_START, 0), chap_display]
                        .concat(),
                ),
                el(
                    id::CHAPTER_ATOM,
                    &[uel(id::CHAPTER_UID, 2002), uel(id::CHAPTER_TIME_START, 1_000_000_000)]
                        .concat(),
                ),
            ]
            .concat(),
        ),
    );
    let simple = |name: &[u8], val: &[u8]| {
        el(id::SIMPLE_TAG, &[el(id::TAG_NAME, name), el(id::TAG_STRING, val)].concat())
    };
    let tags_block = el(
        id::TAGS,
        &[
            el(id::TAG, &[el(id::TARGETS, &[]), simple(b"TITLE", b"Movie")].concat()),
            el(
                id::TAG,
                &[el(id::TARGETS, &uel(id::TAG_CHAPTER_UID, 2002)), simple(b"TITLE", b"From Tags")]
                    .concat(),
            ),
        ]
        .concat(),
    );
    let mut png_payload = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_payload.resize(4104, 0x42);
    let attachments_el = el(
        id::ATTACHMENTS,
        &el(
            id::ATTACHED_FILE,
            &[
                el(id::FILE_NAME, b"cover.png"),
                el(id::FILE_MEDIA_TYPE, b"image/png"),
                uel(id::FILE_UID, 77),
                el(id::FILE_DATA, &png_payload),
            ]
            .concat(),
        ),
    );
    (chapters_el, tags_block, attachments_el)
}

fn synth_mkv_extras(
    include_chapters: bool,
    pad_len: usize,
    seek_attachments: bool,
    att_before_tags: bool,
) -> (Vec<u8>, std::ops::Range<u64>, std::ops::Range<u64>) {
    use profluens_containers::mkv::ebml::id;

    let (chapters_el, tags_block, attachments_el) = synth_mkv_extras_elements();
    let ebml = el(id::EBML, &el(id::DOC_TYPE, b"matroska"));
    let info = el(
        id::INFO,
        &[uel(id::TIMESTAMP_SCALE, 1_000_000), el(&[0x7B, 0xA9], b"Segment Title")].concat(),
    );
    let tracks = el(
        id::TRACKS,
        &el(
            id::TRACK_ENTRY,
            &[
                uel(id::TRACK_NUMBER, 1),
                uel(id::TRACK_UID, 101),
                uel(id::TRACK_TYPE, 2),
                el(id::CODEC_ID, b"A_OPUS"),
                el(id::CODEC_PRIVATE, &opus_head(2, 312)),
                el(id::AUDIO, &el(id::SAMPLING_FREQUENCY, &48_000.0f64.to_be_bytes())),
            ]
            .concat(),
        ),
    );
    let cluster = el(
        id::CLUSTER,
        &[uel(id::TIMESTAMP, 0), el(id::SIMPLE_BLOCK, &[0x81, 0, 0, 0x80, 0x08, 0x01, 0x02])]
            .concat(),
    );
    let seek_entry = |elem_id: &[u8], pos: u64| {
        el(id::SEEK, &[el(id::SEEK_ID, elem_id), uel(id::SEEK_POSITION, pos)].concat())
    };
    let build_sh = |chap_pos: Option<u64>, tags_pos: u64, att_pos: Option<u64>| {
        let mut entries = chap_pos.map_or_else(Vec::new, |pos| seek_entry(id::CHAPTERS, pos));
        entries.extend(seek_entry(id::TAGS, tags_pos));
        if let Some(pos) = att_pos {
            entries.extend(seek_entry(id::ATTACHMENTS, pos));
        }
        el(id::SEEK_HEAD, &entries)
    };
    let pad = el(id::VOID, &vec![0u8; pad_len]);
    let seg_data = ebml.len() as u64 + 12;
    let sh_len =
        build_sh(include_chapters.then_some(0), 0, seek_attachments.then_some(0)).len() as u64;
    let after_cluster = sh_len + (info.len() + tracks.len() + pad.len() + cluster.len()) as u64;
    let chap_pos = include_chapters.then_some(after_cluster);
    let after_chap = after_cluster + if include_chapters { chapters_el.len() as u64 } else { 0 };
    let (tags_pos, att_pos) = if att_before_tags {
        (after_chap + attachments_el.len() as u64, after_chap)
    } else {
        (after_chap, after_chap + tags_block.len() as u64)
    };
    let mut bytes = ebml;
    bytes.extend(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    bytes.extend(build_sh(chap_pos, tags_pos, seek_attachments.then_some(att_pos)));
    for part in [&info, &tracks, &pad, &cluster] {
        bytes.extend(part);
    }
    if include_chapters {
        bytes.extend(&chapters_el);
    }
    if att_before_tags {
        bytes.extend(&attachments_el);
        bytes.extend(&tags_block);
    } else {
        bytes.extend(&tags_block);
        bytes.extend(&attachments_el);
    }
    (
        bytes,
        (seg_data + tags_pos)..(seg_data + tags_pos + tags_block.len() as u64),
        (seg_data + att_pos)..(seg_data + att_pos + attachments_el.len() as u64),
    )
}

#[test]
fn want_chapters_reads_mkv_chapters_and_chapter_tags_without_attachments() {
    use profluens_probe::parts::Chapters;

    let overlaps = |log: &[Need], range: &std::ops::Range<u64>| {
        log.iter().any(|need| need.at < range.end && need.at + need.len as u64 > range.start)
    };

    // Exercise max_tail = 0 and default tail coalescing, with/without Attachments in SeekHead,
    // and with Attachments either trailing Tags or placed between Chapters and Tags.
    for (caps, pad_len, seek_att, att_before_tags) in [
        (Caps { window: 512, max_tail: 0, ..Caps::default() }, 2048, true, false),
        (Caps::default(), (256 << 10) + 4096, true, false),
        (Caps::default(), (256 << 10) + 4096, false, false),
        (Caps::default(), (256 << 10) + 4096, false, true),
        (Caps::default(), (256 << 10) + 4096, true, true),
    ] {
        let (with_chap, _, att_range) = synth_mkv_extras(true, pad_len, seek_att, att_before_tags);
        let (opened_pb, log_pb) = open_with(&with_chap, Want::PLAYBACK, caps);
        let opened_pb = opened_pb.unwrap();
        assert!(!opened_pb.has_meta(), "playback must keep Meta::None");
        let Chapters::Mkv { chapters, tags } = opened_pb.chapters().parts() else {
            panic!("expected Chapters::Mkv, got {:?}", opened_pb.chapters());
        };
        assert!(!chapters.is_empty(), "chapters must be populated");
        assert!(!tags.is_empty(), "tags must be populated for UID-targeted chapter titles");
        assert!(
            !overlaps(&log_pb, &att_range),
            "playback must not read Attachment bytes {att_range:?} (seek_att={seek_att}, before={att_before_tags}): {log_pb:?}"
        );

        let (without_chap, tags_range, att_range_no_chap) =
            synth_mkv_extras(false, pad_len, seek_att, att_before_tags);
        let (opened_no_chap, log_no_chap) = open_with(&without_chap, Want::PLAYBACK, caps);
        let opened_no_chap = opened_no_chap.unwrap();
        assert!(!opened_no_chap.has_meta());
        assert_eq!(opened_no_chap.chapters().parts(), &Chapters::None);
        assert!(
            !overlaps(&log_no_chap, &tags_range),
            "no chapters => tags unread: {log_no_chap:?}"
        );
        assert!(
            !overlaps(&log_no_chap, &att_range_no_chap),
            "no chapters => attachments unread: {log_no_chap:?}"
        );

        if seek_att {
            let (opened_all, log_all) = open_with(&with_chap, Want::ALL, caps);
            let opened_all = opened_all.unwrap();
            assert_eq!(opened_all.chapters().parts(), &Chapters::None);
            let Meta::Mkv(meta_all) = opened_all.meta().parts() else {
                panic!("expected Meta::Mkv under Want::ALL, got {:?}", opened_all.meta());
            };
            assert!(!meta_all.chapters.is_empty() && !meta_all.tags.is_empty());
            assert_eq!(meta_all.pictures.len(), 1);
            assert!(overlaps(&log_all, &att_range), "Want::ALL must read Attachments");
        }
    }
}

/// Earlier Chapters past max_tail must not prevent coalescing trailing Tags and Attachments near
/// EOF.
#[test]
fn mkv_earlier_chapters_past_max_tail_still_coalesces_eof_attachments() {
    use profluens_containers::mkv::ebml::id;

    let (chapters_el, tags_block, attachments_el) = synth_mkv_extras_elements();
    let ebml = el(id::EBML, &el(id::DOC_TYPE, b"matroska"));
    let info = el(id::INFO, &uel(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks = el(
        id::TRACKS,
        &el(
            id::TRACK_ENTRY,
            &[
                uel(id::TRACK_NUMBER, 1),
                uel(id::TRACK_UID, 101),
                uel(id::TRACK_TYPE, 2),
                el(id::CODEC_ID, b"A_OPUS"),
                el(id::CODEC_PRIVATE, &opus_head(2, 312)),
                el(id::AUDIO, &el(id::SAMPLING_FREQUENCY, &48_000.0f64.to_be_bytes())),
            ]
            .concat(),
        ),
    );
    let cluster = el(
        id::CLUSTER,
        &[uel(id::TIMESTAMP, 0), el(id::SIMPLE_BLOCK, &[0x81, 0, 0, 0x80, 0x08, 0x01, 0x02])]
            .concat(),
    );
    let seek = |elem_id: &[u8], pos: u64| {
        el(id::SEEK, &[el(id::SEEK_ID, elem_id), uel(id::SEEK_POSITION, pos)].concat())
    };
    let build_sh = |chap: u64, tags: u64, att: u64| {
        el(
            id::SEEK_HEAD,
            &[seek(id::CHAPTERS, chap), seek(id::TAGS, tags), seek(id::ATTACHMENTS, att)].concat(),
        )
    };
    let pad_before_chap = el(id::VOID, &vec![0u8; (256 << 10) + 1024]);
    let pad_mid = el(id::VOID, &vec![0u8; 12 << 10]);
    let seg_data = ebml.len() as u64 + 12;
    let sh_len = build_sh(0, 0, 0).len() as u64;
    let chap_pos =
        sh_len + (info.len() + tracks.len() + pad_before_chap.len() + cluster.len()) as u64;
    let tags_pos = chap_pos + (chapters_el.len() + pad_mid.len()) as u64;
    let att_pos = tags_pos + tags_block.len() as u64;
    let mut split_tail = ebml;
    split_tail.extend(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    split_tail.extend(build_sh(chap_pos, tags_pos, att_pos));
    for part in [
        &info,
        &tracks,
        &pad_before_chap,
        &cluster,
        &chapters_el,
        &pad_mid,
        &tags_block,
        &attachments_el,
    ] {
        split_tail.extend(part);
    }
    let tight_caps = Caps { max_tail: 8 << 10, ..Caps::default() };
    let (opened_tight, log_tight) = open_with(&split_tail, Want::ALL, tight_caps);
    let opened_tight = opened_tight.unwrap();
    let Meta::Mkv(meta_tight) = opened_tight.meta().parts() else { panic!() };
    assert_eq!(meta_tight.pictures.len(), 1);
    let expected_tail = Need {
        at: seg_data + tags_pos,
        len: (split_tail.len() as u64 - (seg_data + tags_pos)) as usize,
    };
    assert!(
        log_tight.contains(&expected_tail),
        "Tags + Attachments in final 8 KiB must coalesce into {expected_tail:?}: {log_tight:?}"
    );
    assert!(
        log_tight.iter().all(|need| need.at < seg_data + att_pos),
        "no separate Attachment reads expected: {log_tight:?}"
    );
}

/// With Chapters -> Tags -> Cues -> unlisted Attachments, Want::PLAYBACK loads chapters and cues
/// without reading the trailing attachment bytes.
#[test]
fn mkv_playback_cues_prefetch_skips_unlisted_trailing_attachments() {
    use profluens_containers::mkv::ebml::id;
    use profluens_probe::parts::Chapters;

    let (chapters_el, tags_block, attachments_el) = synth_mkv_extras_elements();
    let ebml = el(id::EBML, &el(id::DOC_TYPE, b"matroska"));
    let info = el(id::INFO, &uel(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks = el(
        id::TRACKS,
        &el(
            id::TRACK_ENTRY,
            &[
                uel(id::TRACK_NUMBER, 1),
                uel(id::TRACK_UID, 101),
                uel(id::TRACK_TYPE, 2),
                el(id::CODEC_ID, b"A_OPUS"),
                el(id::CODEC_PRIVATE, &opus_head(2, 312)),
                el(id::AUDIO, &el(id::SAMPLING_FREQUENCY, &48_000.0f64.to_be_bytes())),
            ]
            .concat(),
        ),
    );
    let cluster = el(
        id::CLUSTER,
        &[uel(id::TIMESTAMP, 0), el(id::SIMPLE_BLOCK, &[0x81, 0, 0, 0x80, 0x08, 0x01, 0x02])]
            .concat(),
    );
    let seek = |elem_id: &[u8], pos: u64| {
        el(id::SEEK, &[el(id::SEEK_ID, elem_id), uel(id::SEEK_POSITION, pos)].concat())
    };
    let build_sh = |chap: u64, tags: u64, cues_pos: u64| {
        el(
            id::SEEK_HEAD,
            &[seek(id::CHAPTERS, chap), seek(id::TAGS, tags), seek(id::CUES, cues_pos)].concat(),
        )
    };
    let pad = el(id::VOID, &vec![0u8; (256 << 10) + 4096]);
    let seg_data = ebml.len() as u64 + 12;
    let sh_len = build_sh(0, 0, 0).len() as u64;
    let cluster_pos = sh_len + (info.len() + tracks.len() + pad.len()) as u64;
    let cue_point = el(
        id::CUE_POINT,
        &[
            uel(id::CUE_TIME, 0),
            el(
                id::CUE_TRACK_POSITIONS,
                &[uel(id::CUE_TRACK, 1), uel(id::CUE_CLUSTER_POSITION, cluster_pos)].concat(),
            ),
        ]
        .concat(),
    );
    let cues_el = el(id::CUES, &cue_point);
    let chap_pos = cluster_pos + cluster.len() as u64;
    let tags_pos = chap_pos + chapters_el.len() as u64;
    let cues_pos = tags_pos + tags_block.len() as u64;
    let att_pos = cues_pos + cues_el.len() as u64;
    let mut bytes = ebml;
    bytes.extend(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    bytes.extend(build_sh(chap_pos, tags_pos, cues_pos));
    for part in
        [&info, &tracks, &pad, &cluster, &chapters_el, &tags_block, &cues_el, &attachments_el]
    {
        bytes.extend(part);
    }
    let att_range = (seg_data + att_pos)..(seg_data + att_pos + attachments_el.len() as u64);

    let (opened_pb, log_pb) = open_with(&bytes, Want::PLAYBACK, Caps::default());
    let opened_pb = opened_pb.unwrap();
    assert!(!opened_pb.has_meta());
    assert!(
        matches!(opened_pb.chapters().parts(), Chapters::Mkv { chapters, tags } if !chapters.is_empty() && !tags.is_empty())
    );
    assert_eq!(cues(&opened_pb).1.len(), 1);
    let touched = log_pb
        .iter()
        .any(|need| need.at < att_range.end && need.at + need.len as u64 > att_range.start);
    assert!(!touched, "playback must not read unlisted attachment {att_range:?}: {log_pb:?}");
}

/// Attached images past `max_picture_total` bytes in all are left out of the open's meta.
#[test]
fn an_mkv_open_keeps_attached_pictures_within_max_picture_total() {
    let (count, size) = (8, 64 << 10);
    let mut body = Vec::new();
    for i in 0..count {
        let mut b = el(&[0x46, 0x6E], format!("art{i}.jpg").as_bytes());
        b.extend(el(&[0x46, 0x60], b"image/jpeg"));
        b.extend(el(&[0x46, 0x5C], &vec![0x11; size]));
        body.extend(el(&[0x61, 0xA7], &b));
    }
    let synth = mkv_file(2);
    let cut = synth.clusters[0] as usize;
    let attachments = el(&[0x19, 0x41, 0xA4, 0x69], &body);
    let file = [&synth.bytes[..cut], &attachments, &synth.bytes[cut..]].concat();
    let caps =
        Caps { max_picture: size as u64, max_picture_total: 4 * size as u64, ..Caps::default() };
    let opened = open_with(&file, Want::ALL, caps).0.unwrap();
    let Meta::Mkv(meta) = opened.meta().parts() else { panic!("{:?}", opened.meta()) };
    assert_eq!(meta.pictures.len(), 4);
    assert!(meta.pictures.iter().all(|picture| picture.data.len() == size));
}

const INFO_ID: [u8; 4] = [0x15, 0x49, 0xA9, 0x66];
const TRACKS_ID: [u8; 4] = [0x16, 0x54, 0xAE, 0x6B];

/// The id a SeekHead names it by, how far off it says it lies, and its bytes.
type Part = (Option<[u8; 4]>, i64, Vec<u8>);

/// `parts` in a Segment behind a SeekHead that names those with an id, each moved by its shift.
/// The file and where each part starts.
fn laid(parts: &[Part]) -> (Vec<u8>, Vec<usize>) {
    let mut file = el(&EBML_ID, &el(&[0x42, 0x82], b"matroska"));
    file.extend(SEGMENT_UNKNOWN);
    let segment = file.len();
    let seek = |id: &[u8], pos: u64| {
        el(&[0x4D, 0xBB], &[el(&[0x53, 0xAB], id), uel(&[0x53, 0xAC], pos)].concat())
    };
    let head = |at: &[usize]| {
        let named = parts.iter().zip(at).filter_map(|((id, shift, _), &at)| {
            Some(seek(&(*id)?, (at - segment).saturating_add_signed(*shift as isize) as u64))
        });
        el(&[0x11, 0x4D, 0x9B, 0x74], &named.collect::<Vec<_>>().concat())
    };
    let mut at = Vec::new();
    let mut end = segment + head(&vec![segment; parts.len()]).len();
    for (_, _, part) in parts {
        at.push(end);
        end += part.len();
    }
    file.extend(head(&at));
    parts.iter().for_each(|(_, _, part)| file.extend(part));
    (file, at)
}

/// An Info of 0.5 ms ticks and 6000 of them, a Tracks of one VP8 track, a Cluster at tick 0 and
/// one at tick 2000, to lay out as a test wants them.
fn vp8_parts() -> (Vec<u8>, Vec<u8>, [Vec<u8>; 2]) {
    let ticks = el(&[0x44, 0x89], &6000f64.to_be_bytes());
    let info = el(&INFO_ID, &[uel(&[0x2A, 0xD7, 0xB1], 500_000), ticks].concat());
    let video = el(&[0xE0], &[uel(&[0xB0], 16), uel(&[0xBA], 16)].concat());
    let codec = el(&[0x86], b"V_VP8");
    let entry = [uel(&[0xD7], 1), uel(&[0x73, 0xC5], 1), uel(&[0x83], 1), codec, video].concat();
    let tracks = el(&TRACKS_ID, &el(&[0xAE], &entry));
    let key = [0x10, 0x02, 0x00, 0x9D, 0x01, 0x2A, 0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0];
    let cluster = |tick: u64, pad: usize| {
        let frame = [&key[..], &vec![0; pad]].concat();
        let body = [uel(&[0xE7], tick), el(&[0xA3], &block(1, 0, 0x80, &frame))].concat();
        el(&[0x1F, 0x43, 0xB6, 0x75], &body)
    };
    (info, tracks, [cluster(0, 1000), cluster(2000, 1000)])
}

/// RFC 9559 section 6.1, Info and Tracks may lie behind the Clusters where a SeekHead ahead of
/// them names both, as an edit that outgrows the head leaves them.
#[test]
fn info_and_tracks_behind_the_clusters_are_read_where_the_seek_head_puts_them() {
    let (info, tracks, [first, second]) = vp8_parts();
    let (info_part, tracks_part) = ((Some(INFO_ID), 0, info), (Some(TRACKS_ID), 0, tracks));
    let (first, second) = ((None, 0, first), (None, 0, second));
    let want = open(&laid(&[info_part.clone(), tracks_part.clone(), first.clone()]).0);
    assert_eq!((want.tracks.len(), want.duration_ns), (1, 3_000 * MS));
    let layouts = [
        (1, vec![info_part.clone(), first.clone(), second.clone(), tracks_part.clone()]),
        (1, vec![tracks_part.clone(), first.clone(), second.clone(), info_part.clone()]),
        (0, vec![first.clone(), second.clone(), info_part.clone(), tracks_part.clone()]),
        (0, vec![first.clone(), tracks_part.clone(), info_part.clone(), second.clone()]),
    ];
    for (cluster, parts) in &layouts {
        let (file, at) = laid(parts);
        // the window holding all of it, a part of the head alone and the head with a Cluster
        for window in [256 << 10, 64, at[*cluster] + 40] {
            let caps = Caps { window, ..Caps::default() };
            let (o, log) = open_with(&file, Want::ALL, caps);
            let o = o.unwrap();
            assert_eq!((&o.tracks, o.duration_ns), (&want.tracks, want.duration_ns), "{window}");
            assert_eq!(&o.head[..], &file[..at[*cluster]], "the head is the file's own start");
            let Index::Mkv(p) = o.index().parts() else { panic!("{:?}", o.index()) };
            assert_eq!((p.tick, p.first_cluster), (500_000, at[*cluster] as u64));
            assert!(window < file.len() || log.len() == 1, "all of it in the window, {log:?}");
        }
    }
}

/// Cues are timed by a TimestampScale read behind the Clusters, held in the window or not.
#[test]
fn cues_take_the_scale_of_an_info_behind_the_clusters() {
    let (info, tracks, [first, second]) = vp8_parts();
    let point = |tick: u64, pos: usize| {
        let place = el(&[0xB7], &[uel(&[0xF7], 1), uel(&[0xF1], pos as u64)].concat());
        el(&[0xBB], &[uel(&[0xB3], tick), place].concat())
    };
    let index = |at: [usize; 2]| el(&CUES_ID, &[point(0, at[0]), point(2000, at[1])].concat());
    let parts = |at: [usize; 2]| {
        let front = (Some(TRACKS_ID), 0, tracks.clone());
        let clusters = [(None, 0, first.clone()), (None, 0, second.clone())];
        let back = [(Some(INFO_ID), 0, info.clone()), (Some(CUES_ID), 0, index(at))];
        [vec![front], clusters.to_vec(), back.to_vec()].concat()
    };
    let (_, at) = laid(&parts([0, 0]));
    let segment = el(&EBML_ID, &el(&[0x42, 0x82], b"matroska")).len() + SEGMENT_UNKNOWN.len();
    let (file, _) = laid(&parts([at[1] - segment, at[2] - segment]));
    let want = vec![(0, at[1] as u64), (1_000 * MS, at[2] as u64)];
    for (window, max_tail) in [(256 << 10, 1 << 20), (64, 1 << 20), (64, 0)] {
        let caps = Caps { window, max_tail, ..Caps::default() };
        let o = open_with(&file, Want::ALL, caps).0.unwrap();
        assert_eq!(cues(&o).1, want, "a window of {window}, a tail of {max_tail}");
    }
}

/// A SeekHead that puts Tracks where something else is, past the end or past the cap leaves the
/// file without them, one that does so for Info leaves the defaults.
#[test]
fn a_seek_head_that_misses_tracks_or_info_is_no_place_for_them() {
    let (info, tracks, [first, second]) = vp8_parts();
    let clusters = [(None, 0, first), (None, 0, second)];
    let past_end = i64::MAX - (1 << 32);
    for shift in [1, -900, 4096, past_end] {
        for window in [256 << 10, 64] {
            let caps = Caps { window, ..Caps::default() };
            let front = [(Some(INFO_ID), 0, info.clone())];
            let back = [(Some(TRACKS_ID), shift, tracks.clone())];
            let (file, _) = laid(&[&front[..], &clusters, &back].concat());
            let (o, log) = open_with(&file, Want::ALL, caps);
            assert_eq!(o.err(), Some(OpenError::NoTracks), "Tracks off by {shift}");
            assert!(log.iter().all(|n| n.at + n.len as u64 <= file.len() as u64 + 12), "{log:?}");
            let front = [(Some(TRACKS_ID), 0, tracks.clone())];
            let back = [(Some(INFO_ID), shift, info.clone())];
            let (file, _) = laid(&[&front[..], &clusters, &back].concat());
            let o = open_with(&file, Want::ALL, caps).0.unwrap();
            let Index::Mkv(p) = o.index().parts() else { panic!("{:?}", o.index()) };
            assert_eq!((p.tick, o.duration_ns), (1_000_000, 0), "Info off by {shift}");
        }
    }
    // cut in Tracks, and Tracks stating more than the file holds
    let front = [(Some(INFO_ID), 0, info)];
    let (file, at) = laid(&[&front[..], &clusters, &[(Some(TRACKS_ID), 0, tracks)]].concat());
    let cut = &file[..file.len() - 4];
    assert_eq!(open_with(cut, Want::ALL, Caps::default()).0.err(), Some(OpenError::NoTracks));
    let mut huge = file.clone();
    huge[at[3] + 7] = 0x03;
    let (o, log) = open_with(&huge, Want::ALL, Caps { window: 64, ..Caps::default() });
    assert_eq!(o.err(), Some(OpenError::NoTracks));
    assert!(log.iter().all(|n| n.len <= file.len()), "{log:?}");
    let head = at[1] as u64;
    let (o, _) = open_with(&file, Want::ALL, Caps { max_head: head + 8, ..Caps::default() });
    assert_eq!(o.err(), Some(OpenError::NoTracks), "past the cap with the head");
}

/// RFC 9559 section 15.1, the picture is cropped before it is resized, so DisplayWidth and
/// DisplayHeight are the shape of what the crop leaves.
#[test]
fn a_crop_is_handed_on_and_taken_off_before_the_pixel_aspect() {
    let (info, _, [first, _]) = vp8_parts();
    let track = |crop: [u64; 4], display: Option<(u64, u64)>| {
        let [left, top, right, bottom] = crop;
        let mut video = [uel(&[0xB0], 320), uel(&[0xBA], 240)].concat();
        for (id, pixels) in [(0xCC, left), (0xBB, top), (0xDD, right), (0xAA, bottom)] {
            video.extend(uel(&[0x54, id], pixels));
        }
        if let Some((width, height)) = display {
            video.extend([uel(&[0x54, 0xB0], width), uel(&[0x54, 0xBA], height)].concat());
        }
        let codec = el(&[0x86], b"V_VP8");
        let entry = [uel(&[0xD7], 1), uel(&[0x83], 1), codec, el(&[0xE0], &video)].concat();
        let tracks = el(&TRACKS_ID, &el(&[0xAE], &entry));
        let parts = [info.clone(), tracks, first.clone()].map(|part| (None, 0, part));
        open(&laid(&parts).0).tracks[0]
    };
    for (crop, display, par) in [
        ([0, 40, 0, 40], Some((320, 160)), (1, 1)),
        ([0, 40, 0, 40], Some((320, 240)), (2, 3)),
        ([40, 0, 40, 0], Some((320, 240)), (4, 3)),
        ([8, 6, 4, 2], None, (1, 1)),
        ([0; 4], Some((320, 160)), (3, 2)),
        // one that leaves nothing is none
        ([160, 0, 160, 0], Some((320, 160)), (3, 2)),
        ([0, 0, 0, u64::MAX], Some((320, 160)), (3, 2)),
    ] {
        let track = track(crop, display);
        assert_eq!((track.width, track.height), (320, 240), "the coded size stays");
        assert_eq!(track.par, par, "{crop:?} shown as {display:?}");
        let [left, top, right, bottom] = crop.map(|pixels| pixels as u32);
        let want = Crop { left, top, right, bottom };
        let kept = want.of(320, 240).map_or(Crop::default(), |_| want);
        assert_eq!(track.crop, kept);
    }
}

const SEEK_HEAD_ID: [u8; 4] = [0x11, 0x4D, 0x9B, 0x74];

/// `front`, two Clusters, the Cues, `back` and a second SeekHead that names what lies behind the
/// Clusters, the first naming `front` and the second alone, as mkvpropedit leaves a file whose
/// head has no room for more. Where each part starts, the Clusters behind `front`.
fn hopped(front: &[Part], clusters: &[Vec<u8>; 2], back: &[Part]) -> (Vec<u8>, Vec<usize>) {
    let segment = el(&EBML_ID, &el(&[0x42, 0x82], b"matroska")).len() + SEGMENT_UNKNOWN.len();
    let build = |at: &[usize]| {
        let pos = |part: usize| at.get(part).map_or(0, |at| (at - segment) as u64);
        let point = |tick: u64, part: usize| {
            let place = el(&[0xB7], &[uel(&[0xF7], 1), uel(&[0xF1], pos(part))].concat());
            el(&[0xBB], &[uel(&[0xB3], tick), place].concat())
        };
        let first = front.len();
        let cues = el(&CUES_ID, &[point(0, first), point(2000, first + 1)].concat());
        let mut parts = front.to_vec();
        parts.extend(clusters.iter().map(|cluster| (None, 0, cluster.clone())));
        parts.push((None, 0, cues));
        parts.extend(back.iter().map(|(_, _, part)| (None, 0, part.clone())));
        let named = std::iter::once(Some(CUES_ID)).chain(back.iter().map(|part| part.0));
        let seeks = named.enumerate().filter_map(|(n, id)| {
            let place = uel(&[0x53, 0xAC], pos(first + 2 + n));
            Some(el(&[0x4D, 0xBB], &[el(&[0x53, 0xAB], &id?), place].concat()))
        });
        let second = el(&SEEK_HEAD_ID, &seeks.collect::<Vec<_>>().concat());
        parts.push((Some(SEEK_HEAD_ID), 0, second));
        laid(&parts)
    };
    let (_, at) = build(&[]);
    build(&at)
}

/// The second SeekHead names all the first does not (RFC 9559 section 6.3), so the open reads it.
#[test]
fn what_a_second_seek_head_names_is_read_as_what_the_first_does() {
    let (info, tracks, clusters) = vp8_parts();
    let (chapters, _, attachments) = synth_mkv_extras_elements();
    let (info, tracks) = ((Some(INFO_ID), 0, info), (Some(TRACKS_ID), 0, tracks));
    let tags = tags_el(&[(1, "BPS", "12506"), (1, "DIRECTOR", "Someone")]);
    let extras = vec![
        (Some(TAGS_ID), 0, tags),
        (Some([0x10, 0x43, 0xA7, 0x70]), 0, chapters),
        (Some([0x19, 0x41, 0xA4, 0x69]), 0, attachments),
    ];
    let layouts = [
        (vec![info.clone(), tracks.clone()], extras.clone()),
        (vec![info.clone()], [vec![tracks.clone()], extras.clone()].concat()),
        (vec![], [extras.clone(), vec![tracks, info]].concat()),
    ];
    for (front, back) in &layouts {
        let (file, at) = hopped(front, &clusters, back);
        let first = at[front.len()];
        let want = vec![(0, first as u64), (1_000 * MS, at[front.len() + 1] as u64)];
        // the window holding all of it, a part of the head alone and the head with a Cluster
        for window in [256 << 10, 64, first + 40] {
            let how = format!("{} in front, a window of {window}", front.len());
            let (o, log) = open_with(&file, Want::ALL, Caps { window, ..Caps::default() });
            let o = o.unwrap();
            assert_eq!(cues(&o), (first as u64, want.clone(), Some(at[front.len() + 2] as u64)));
            assert_eq!((o.tracks[0].bitrate, o.duration_ns), (12_506, 3_000 * MS), "{how}");
            let Meta::Mkv(meta) = o.meta().parts() else { panic!("{how}, {:?}", o.meta()) };
            assert_eq!((&meta.tags, &meta.chapters), (&extras[0].2, &extras[1].2), "{how}");
            assert_eq!(meta.pictures.len(), 1, "{how}");
            assert_eq!(&o.head[..], &file[..first], "the head is the file's own start");
            assert!(window < file.len() || log.len() == 1, "all of it in the window, {log:?}");
        }
        if front.len() == 2 {
            let caps = Caps { window: first + 40, ..Caps::default() };
            let log = open_with(&file, Want::ALL, caps).1;
            let reads: Vec<u64> = log.iter().take(4).map(|need| need.at).collect();
            let (cues, second) = (at[4] as u64, at[at.len() - 1] as u64);
            assert_eq!(reads, [0, second, second, cues], "one read of all it names, {log:?}");
        }
    }
}

/// A first SeekHead that puts the second where something else is, past the end or past the cap
/// leaves the file as one without it.
#[test]
fn a_second_seek_head_that_is_not_there_costs_only_what_it_names() {
    let (info, tracks, clusters) = vp8_parts();
    let front = [(Some(INFO_ID), 0, info), (Some(TRACKS_ID), 0, tracks)];
    let (file, at) = hopped(&front, &clusters, &[]);
    let second = at[at.len() - 1];
    let mut huge = file.clone();
    huge[second + 7] = 0x03;
    let cases = [
        ("cut before it", file[..second].to_vec()),
        ("cut in it", file[..second + 20].to_vec()),
        ("past the end", huge),
    ];
    for (what, bytes) in &cases {
        for window in [256 << 10, 64] {
            let (o, log) = open_with(bytes, Want::ALL, Caps { window, ..Caps::default() });
            let o = o.unwrap();
            assert_eq!((cues(&o).1, o.tracks.len()), (vec![], 1), "{what}");
            assert!(log.iter().all(|need| need.len <= bytes.len()), "{what} {log:?}");
        }
    }
}
