#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_containers::bare::BareKind;
use profluens_core::fetch::{Need, Window};
use profluens_probe::parts::{Index, Meta};
use profluens_probe::sniff::head::Mp4HeadAt;
use profluens_probe::{Caps, Kind, OpenError, Opened, TrackKind, Want};

fn bare(name: &str) -> Vec<u8> {
    fixture(&format!("plugins/containers/tests/fixtures/bare/{name}"))
}

/// The head of the one track of a Matroska file.
fn mkv_head(bytes: &[u8]) -> Vec<u8> {
    let o = open(bytes);
    o.codec_head(&o.tracks[0]).to_vec()
}

/// What the tunnel opener reads of a bare file today.
fn fhs_bare(bytes: &[u8], kind: BareKind) -> Vec<Need> {
    let mut log = Vec::new();
    reads(&mut profluens_containers::bare::OpenAt::new(bytes.len() as u64, kind), bytes, &mut log)
        .unwrap();
    log
}

/// The opens with a window too small for the head read no more than the tunnel's opener.
fn no_more_than_today(bytes: &[u8], kind: BareKind) -> Opened {
    let (o, log) = open_with(bytes, Want::ALL, Caps::default());
    assert_eq!(log.len(), 1, "the window holds the file, {log:?}");
    let caps = Caps { window: 64, ..Caps::default() };
    let (small, log) = open_with(bytes, Want::ALL, caps);
    let today = fhs_bare(bytes, kind);
    assert!(log.len() <= today.len() + 1, "{log:?} against {today:?}");
    let read: usize = log.iter().map(|n| n.len).sum();
    assert!(read <= today.iter().map(|n| n.len).sum::<usize>() + 64, "{log:?} against {today:?}");
    let (o, small) = (o.unwrap(), small.unwrap());
    assert_eq!(o.tracks, small.tracks);
    o
}

#[test]
fn flac_is_one_track_with_its_blocks() {
    let b = bare("tone.flac");
    let o = no_more_than_today(&b, BareKind::Flac);
    assert_eq!(o.kind, Kind::Flac);
    let t = &o.tracks[0];
    assert_eq!(
        (t.id, t.kind, t.family, t.channels, t.rate, t.depth),
        (1, TrackKind::Audio, "flac", 1, 48_000, 16)
    );
    assert!(t.bitrate > 50_000 && t.bitrate < 400_000, "{}", t.bitrate);
    assert_eq!(o.duration_ns, 2_000 * MS);
    let Index::Bare(h) = o.index().parts() else { panic!("{:?}", o.index()) };
    assert_eq!(o.codec_head(t), h.head);
    assert_eq!(
        o.codec_head(t),
        mkv_head(&bare("flac.mka")),
        "fLaC and STREAMINFO as Matroska holds them"
    );
    let Meta::Bare { raw, flac: true, .. } = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert_eq!((raw.comments.len(), raw.pictures.len()), (1, 1));
    assert!(o.head.is_empty(), "baresrc reads from the BareHead");
}

#[test]
fn mp3_is_one_track_with_its_id3_tag() {
    let b = bare("tone.mp3");
    let o = no_more_than_today(&b, BareKind::Mp3);
    let t = &o.tracks[0];
    assert_eq!((t.family, t.channels, t.rate, t.bitrate, t.depth), ("mp3", 2, 44_100, 128_000, 16));
    assert!(o.codec_head(t).is_empty(), "no head for MPEG audio");
    assert!((o.duration_ns as i64 - 78 * 26_122_448).abs() < MS as i64, "{}", o.duration_ns);
    let Meta::Bare { raw, flac: false, .. } = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert!(!raw.id3v2().is_empty());
}

#[test]
fn adts_is_one_track() {
    let b = bare("tone.aac");
    let o = no_more_than_today(&b, BareKind::Adts);
    let t = &o.tracks[0];
    assert_eq!((t.family, t.channels, t.rate, t.depth), ("aac", 1, 48_000, 16));
    assert_eq!(o.codec_head(t), mkv_head(&bare("aac.mka")), "the AudioSpecificConfig");
    assert!((o.duration_ns as i64 - 94 * 21_333_333).abs() < 50 * MS as i64, "{}", o.duration_ns);
}

#[test]
fn m4a_opens_its_audio_track_and_moov() {
    let b = own("tone.m4a");
    let (o, log) = open_with(&b, Want::ALL, Caps::default());
    let o = o.unwrap();
    assert_eq!(log, [Need { at: 0, len: b.len() }]);
    assert_eq!(o.kind, Kind::Mp4);
    let audio: Vec<_> = o.tracks.iter().filter(|t| t.kind == TrackKind::Audio).collect();
    assert_eq!(audio.len(), 1);
    let t = audio[0];
    assert_eq!((t.family, t.channels, t.rate, t.depth), ("aac", 1, 48_000, 16));
    assert_eq!(o.codec_head(t), mkv_head(&bare("aac.mka")), "the AudioSpecificConfig");
    assert!(t.bitrate > 50_000, "{}", t.bitrate);
    assert!((o.duration_ns as i64 - 2_005 * MS as i64).abs() < 2 * MS as i64, "{}", o.duration_ns);
    assert!(o.head.starts_with(&b[..8]));
    let Meta::Moov(r) = o.meta().parts() else { panic!("{:?}", o.meta()) };
    assert_eq!(&o.head[r.start + 4..r.start + 8], b"moov");
    // the tunnel read a window then the head machine over it
    let mut today = Vec::new();
    let w = reads(&mut Window::new(0, (256 << 10).min(b.len())), &b, &mut today).unwrap();
    reads(&mut Mp4HeadAt::new(&w, b.len() as u64), &b, &mut today).unwrap();
    assert!(log.len() <= today.len());
}

#[test]
fn broken_files_are_refused() {
    let junk = b"nothing like audio at all".repeat(100);
    assert!(matches!(open_with(&junk, Want::ALL, Caps::default()).0, Err(OpenError::Unknown(_))));
    let mut f = bare("tone.flac");
    f.truncate(30);
    let (o, _) = open_with(&f, Want::ALL, Caps::default());
    let Err(e @ OpenError::Bare(_)) = &o else { panic!("{o:?}") };
    let cause = std::error::Error::source(e)
        .and_then(|c| c.downcast_ref::<profluens_containers::bare::BareError>());
    assert!(matches!(cause, Some(profluens_containers::bare::BareError::Malformed(_))), "{o:?}");
}

#[test]
fn a_refused_bare_head_states_its_cause_once_in_an_error_chain() {
    let mut f = bare("tone.flac");
    f.truncate(30);
    let (o, _) = open_with(&f, Want::ALL, Caps::default());
    let Err(e @ OpenError::Bare(_)) = &o else { panic!("{o:?}") };
    let cause = std::error::Error::source(e).unwrap().to_string();
    let mut chain = e.to_string();
    let mut next = std::error::Error::source(e);
    while let Some(link) = next {
        chain.push_str(": ");
        chain.push_str(&link.to_string());
        next = link.source();
    }
    assert_eq!(chain, format!("the bare audio head is refused: {cause}"));
    assert_eq!(chain.matches(cause.as_str()).count(), 1, "{chain}");
}

#[test]
fn a_batch_error_of_a_refused_head_leads_to_the_same_cause() {
    let mut cut = bare("tone.flac");
    cut.truncate(30);
    let (opened, _) = open_with(&cut, Want::ALL, Caps::default());
    let Err(refused @ OpenError::Bare(_)) = opened else { panic!("{opened:?}") };
    let cause = std::error::Error::source(&refused).unwrap().to_string();
    let batched = profluens_probe::BatchError::Fetch(refused);
    let got = std::error::Error::source(&batched).map(ToString::to_string);
    assert_eq!(got, Some(cause));
}

fn flac_parts() -> (Vec<u8>, Vec<u8>) {
    let src = bare("tone.flac");
    let mut pos = 4usize;
    let mut streaminfo = Vec::new();
    loop {
        let hdr = &src[pos..pos + 4];
        let last = hdr[0] & 0x80 != 0;
        let kind = hdr[0] & 0x7F;
        let len = u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]) as usize;
        if kind == 0 {
            streaminfo = src[pos + 4..pos + 4 + len].to_vec();
        }
        pos += 4 + len;
        if last {
            break;
        }
    }
    (streaminfo, src[pos..].to_vec())
}

fn push_flac_block(out: &mut Vec<u8>, last: bool, kind: u8, body: &[u8]) {
    let len = body.len() as u32;
    out.push(if last { 0x80 | kind } else { kind });
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    out.extend_from_slice(body);
}

fn flac_chapter_comment() -> Vec<u8> {
    let mut comment = 4u32.to_le_bytes().to_vec();
    comment.extend_from_slice(b"test");
    comment.extend_from_slice(&2u32.to_le_bytes());
    for entry in [&b"CHAPTER001=00:00:00.000"[..], b"CHAPTER001NAME=Intro"] {
        comment.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        comment.extend_from_slice(entry);
    }
    comment
}

/// The speakers a FLAC's comment states, in its head or past a picture that is not read.
#[test]
fn a_flac_comment_states_the_speakers() {
    let (streaminfo, audio_frames) = flac_parts();
    let entry = b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8";
    let mut comment = [0u32.to_le_bytes(), 1u32.to_le_bytes()].concat();
    comment.extend_from_slice(&(entry.len() as u32).to_le_bytes());
    comment.extend_from_slice(entry);
    for picture in [0, 1 << 20] {
        let mut flac = b"fLaC".to_vec();
        push_flac_block(&mut flac, false, 0, &streaminfo);
        push_flac_block(&mut flac, false, 6, &vec![0x5A; picture]);
        push_flac_block(&mut flac, true, 4, &comment);
        flac.extend_from_slice(&audio_frames);
        for want in [Want::ALL, Want::PLAYBACK] {
            let opened = open_with(&flac, want, Caps::default()).0.unwrap();
            assert_eq!(opened.tracks[0].layout, 0x8, "{picture} octets of picture, {want:?}");
        }
    }
    let plain = open_with(&bare("tone.flac"), Want::ALL, Caps::default()).0.unwrap();
    assert_eq!(plain.tracks[0].layout, 0x4, "one channel is the centre");
}

/// Playback open skips FLAC PICTURE blocks past the initial window without reading their bytes,
/// while still reading a following VORBIS_COMMENT block for chapters.
#[test]
fn flac_playback_skips_picture_block_without_reading_it() {
    use profluens_probe::parts::Chapters;

    let (streaminfo, audio_frames) = flac_parts();
    let comment = flac_chapter_comment();
    let picture = vec![0x5Au8; 1 << 20];

    let mut flac = b"fLaC".to_vec();
    push_flac_block(&mut flac, false, 0, &streaminfo);
    let pic_start = flac.len() as u64;
    push_flac_block(&mut flac, false, 6, &picture);
    let pic_end = flac.len() as u64;
    push_flac_block(&mut flac, true, 4, &comment);
    flac.extend_from_slice(&audio_frames);

    let caps = Caps::default();
    let (opened_pb, log_pb) = open_with(&flac, Want::PLAYBACK, caps);
    let opened_pb = opened_pb.unwrap();
    assert!(!opened_pb.has_meta());
    let Chapters::Flac(blocks) = opened_pb.chapters().parts() else {
        panic!("expected Chapters::Flac, got {:?}", opened_pb.chapters());
    };
    assert_eq!(blocks, std::slice::from_ref(&comment));
    let unread_pic = (caps.window as u64).max(pic_start)..pic_end;
    let touched_pic = log_pb
        .iter()
        .any(|need| need.at < unread_pic.end && need.at + need.len as u64 > unread_pic.start);
    assert!(
        !touched_pic,
        "FLAC playback must not read picture bytes past window {unread_pic:?}: {log_pb:?}"
    );
    let total_read: usize = log_pb.iter().map(|need| need.len).sum();
    assert!(
        total_read <= caps.window + 4096,
        "FLAC playback read {total_read} bytes, expected <= {}",
        caps.window + 4096
    );

    let (opened_all, _) = open_with(&flac, Want::ALL, caps);
    let opened_all = opened_all.unwrap();
    let Meta::Bare { raw, flac: true, .. } = opened_all.meta().parts() else {
        panic!("expected Meta::Bare, got {:?}", opened_all.meta());
    };
    assert!(flac.starts_with(&raw.head), "RawTags.head must stay a file prefix");
    assert_eq!((raw.comments.len(), raw.pictures.len()), (1, 1));
    assert_eq!(raw.span(&raw.comments[0]), comment.as_slice());
    assert_eq!(raw.span(&raw.pictures[0]).len(), picture.len());
}

/// Padding before comments preserves RawTags.head as a file prefix, and a first audio frame
/// straddling the initial window boundary opens cleanly under every Want mode.
#[test]
fn flac_boundary_frame_and_prefix_contract() {
    let (streaminfo, audio_frames) = flac_parts();
    let comment = flac_chapter_comment();
    let caps = Caps::default();

    let mut padded = b"fLaC".to_vec();
    push_flac_block(&mut padded, false, 0, &streaminfo);
    push_flac_block(&mut padded, false, 1, &vec![0u8; 300 << 10]);
    push_flac_block(&mut padded, true, 4, &comment);
    padded.extend_from_slice(&audio_frames);
    let (opened_pad_all, _) = open_with(&padded, Want::ALL, caps);
    let opened_pad_all = opened_pad_all.unwrap();
    let Meta::Bare { raw: pad_raw, flac: true, .. } = opened_pad_all.meta().parts() else {
        panic!("expected Meta::Bare, got {:?}", opened_pad_all.meta());
    };
    assert!(padded.starts_with(&pad_raw.head), "padded RawTags.head must be a file prefix");
    assert_eq!(pad_raw.comments.len(), 1);
    assert_eq!(pad_raw.span(&pad_raw.comments[0]), comment.as_slice());
    let mut direct_log = Vec::new();
    let (_, direct_raw) = reads(
        &mut profluens_containers::bare::OpenAt::new(padded.len() as u64, BareKind::Flac)
            .with_pictures(false),
        &padded,
        &mut direct_log,
    )
    .unwrap();
    assert!(padded.starts_with(&direct_raw.head), "without_pictures RawTags.head must be prefix");
    assert_eq!(direct_raw.comment_blocks().collect::<Vec<_>>(), vec![comment.as_slice()]);

    let mut straddle = b"fLaC".to_vec();
    push_flac_block(&mut straddle, false, 0, &streaminfo);
    let pad_body_len = (caps.window - 1) - straddle.len() - 4;
    push_flac_block(&mut straddle, true, 1, &vec![0u8; pad_body_len]);
    assert_eq!(straddle.len(), caps.window - 1);
    straddle.extend_from_slice(&audio_frames);
    for want in [Want::TRACKS, Want::PLAYBACK, Want::ALL] {
        let (opened_straddle, _) = open_with(&straddle, want, caps);
        let opened_straddle = opened_straddle
            .unwrap_or_else(|err| panic!("{want:?} failed on boundary frame: {err:?}"));
        let Index::Bare(head) = opened_straddle.index().parts() else {
            panic!("expected Index::Bare");
        };
        assert_eq!(head.first, (caps.window - 1) as u64, "{want:?}");
        assert_eq!(opened_straddle.duration_ns, 2_000 * MS, "{want:?}");
    }
}

/// The tracks alone leave the tag bytes, the open reads the same.
#[test]
fn the_meta_unwanted_is_none() {
    let (o, _) = open_with(&bare("tone.flac"), Want::TRACKS, Caps::default());
    let o = o.unwrap();
    assert!(!o.has_meta());
    assert!(matches!(o.index().parts(), Index::Bare(_)), "baresrc needs the head");
}
