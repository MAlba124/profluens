//! The depth and the chroma of a VP9 track, which few files state outside its frames.
#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_core::fetch::Need;
use profluens_probe::{Caps, Chroma, TrackKind, Want};

const VP9: MkvTrack<'static> =
    MkvTrack { codec: b"V_VP9", private: &[], mapping: None, extra: &[] };
const WANTS: [Want; 3] = [Want::TRACKS, Want::PLAYBACK, Want::ALL];

/// Fields of a value and its bits, the first on top.
fn pack(fields: &[(u32, usize)]) -> Vec<u8> {
    let bits: Vec<u8> = fields
        .iter()
        .flat_map(|&(value, len)| (0..len).rev().map(move |at| (value >> at & 1) as u8))
        .collect();
    let octet =
        |bits: &[u8]| bits.iter().enumerate().fold(0, |out, (at, bit)| out | bit << (7 - at));
    bits.chunks(8).map(octet).collect()
}

/// A frame of `len` bytes, its header (VP9 bitstream section 6.2) a keyframe's of BT.709 unless
/// `inter`. `twelve` counts in profiles 2 and 3, 4:4:4 is what 1 and 3 sample.
fn frame(profile: u32, twelve: bool, inter: bool, len: usize) -> Vec<u8> {
    let mut fields = vec![(2, 2), (profile & 1, 1), (profile >> 1, 1)];
    fields.extend((profile == 3).then_some((0, 1)));
    fields.extend([(0, 1), (u32::from(inter), 1), (1, 1), (0, 1), (0x49_8342, 24)]);
    fields.extend((profile >= 2).then_some((u32::from(twelve), 1)));
    fields.extend([(2, 3), (0, 1)]);
    if profile & 1 == 1 {
        fields.extend([(0, 1), (0, 1), (0, 1)]);
    }
    let mut out = pack(&fields);
    out.resize(len.max(out.len()), 0);
    out
}

/// The depth and the chroma an open that wants `want` gives, and its reads.
fn probed(file: &[u8], want: Want, caps: Caps) -> (u8, Chroma, Vec<Need>) {
    let (opened, log) = open_with(file, want, caps);
    let opened = opened.unwrap();
    let track = opened.tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap();
    assert_eq!(track.family, "vp9");
    (track.depth, track.chroma, log)
}

#[track_caller]
fn states(file: &[u8], depth: u8, chroma: Chroma) {
    for want in WANTS {
        let (got_depth, got_chroma, _) = probed(file, want, Caps::default());
        assert_eq!((got_depth, got_chroma), (depth, chroma), "{want:?}");
    }
}

#[test]
fn a_first_keyframe_states_what_the_private_leaves_out() {
    for (profile, twelve, depth, chroma) in [
        (0, false, 8, Chroma::C420),
        (1, false, 8, Chroma::C444),
        (2, false, 10, Chroma::C420),
        (2, true, 12, Chroma::C420),
        (3, true, 12, Chroma::C444),
    ] {
        let key = frame(profile, twelve, false, 400);
        states(&mkv(&VP9, &[simple_block(1, &key)]).0, depth, chroma);
        let group = el(&[0xA0], &el(&[0xA1], &block(1, 0, 0, &key)));
        states(&mkv(&VP9, &[group]).0, depth, chroma);
    }
    // a track marked SDR, which no open reads for HDR10+
    let sdr =
        el(&[0xE0], &el(&[0x55, 0xB0], &[uel(&[0x55, 0xBA], 1), uel(&[0x55, 0xBB], 1)].concat()));
    let track = MkvTrack { extra: &sdr, ..VP9 };
    states(&mkv(&track, &[simple_block(1, &frame(2, false, false, 400))]).0, 10, Chroma::C420);
}

/// What the CodecPrivate states stands, all of it is no read and a part is filled in.
#[test]
fn a_private_wins_over_the_frame() {
    let whole = [1, 1, 2, 3, 1, 10, 4, 1, 1];
    let track = MkvTrack { private: &whole, ..VP9 };
    let (file, first) = mkv(&track, &[simple_block(1, &frame(3, true, false, 400))]);
    states(&file, 10, Chroma::C420);
    let caps = Caps { window: 64, ..Caps::default() };
    let (depth, _, log) = probed(&file, Want::TRACKS, caps);
    assert_eq!(depth, 10);
    // the head machine peeks at the Cluster's element head
    assert!(log.iter().all(|n| n.at + n.len as u64 <= first || n.len <= 12), "{log:?}");
    let track = MkvTrack { private: &[3, 1, 10], ..VP9 };
    states(&mkv(&track, &[simple_block(1, &frame(3, true, false, 400))]).0, 10, Chroma::C444);
}

/// Unknown and not 8 bit where no plain keyframe comes first.
#[test]
fn what_nothing_states_is_unknown() {
    let (key, inter) = (frame(2, false, false, 400), frame(2, false, true, 400));
    for blocks in [
        vec![simple_block(1, &inter), simple_block(1, &key)],
        vec![simple_block(1, &[])],
        vec![simple_block(2, &key)],
        // Xiph laced
        vec![el(&[0xA3], &block(1, 0, 0x82, &key))],
        vec![],
    ] {
        states(&mkv(&VP9, &blocks).0, 0, Chroma::Unknown);
    }
}

/// ContentEncodings that strip the frames' first octets or deflate them.
#[test]
fn a_stripped_header_is_put_back() {
    let key = frame(2, true, false, 400);
    let encodings = |algo: u64, settings: &[u8]| {
        let how = [uel(&[0x42, 0x54], algo), el(&[0x42, 0x55], settings)].concat();
        el(&[0x6D, 0x80], &el(&[0x62, 0x40], &el(&[0x50, 0x34], &how)))
    };
    for cut in [1, 3] {
        let extra = encodings(3, &key[..cut]);
        let track = MkvTrack { extra: &extra, ..VP9 };
        states(&mkv(&track, &[simple_block(1, &key[cut..])]).0, 12, Chroma::C420);
    }
    let extra = encodings(0, &[]);
    let track = MkvTrack { extra: &extra, ..VP9 };
    states(&mkv(&track, &[simple_block(1, &key)]).0, 0, Chroma::Unknown);
}

/// A few KiB at the first Cluster where the window does not hold it, one more past another track's
/// blocks. The frame's bulk is not read.
#[test]
fn the_frame_is_one_small_read() {
    const MIB: usize = 1 << 20;
    let caps = Caps { window: 64, ..Caps::default() };
    let key = simple_block(1, &frame(2, false, false, MIB));
    let past = |log: &[Need], first: u64| -> Vec<Need> {
        let of = |n: &&Need| n.at + n.len as u64 > first && n.len > 12;
        log.iter().filter(of).copied().collect()
    };
    for want in [Want::TRACKS, Want { index: true, ..Want::TRACKS }] {
        let (file, first) = mkv(&VP9, std::slice::from_ref(&key));
        let (depth, _, log) = probed(&file, want, caps);
        assert_eq!(
            (depth, past(&log, first)),
            (10, vec![Need { at: first, len: 4096 }]),
            "{want:?}"
        );
        // audio ahead, more than a read of it
        let (file, first) = mkv(&VP9, &[simple_block(2, &vec![0x82; MIB]), key.clone()]);
        let at = (file.len() - key.len()) as u64;
        let (depth, _, log) = probed(&file, want, caps);
        let reads = vec![Need { at: first, len: 4096 }, Need { at, len: 4096 }];
        assert_eq!((depth, past(&log, first)), (10, reads), "{want:?}");
    }
}

/// FFmpeg's own files, a WebM without a CodecPrivate and an MP4 with its `vpcC`.
#[test]
fn files_ffmpeg_writes_state_what_they_hold() {
    for (pixels, profile, depth, chroma) in [
        ("yuv420p", "0", 8, Chroma::C420),
        ("yuv444p", "1", 8, Chroma::C444),
        ("yuv422p", "1", 8, Chroma::C422),
        ("yuv420p10le", "2", 10, Chroma::C420),
        ("yuv420p12le", "2", 12, Chroma::C420),
        ("yuv444p10le", "3", 10, Chroma::C444),
    ] {
        for name in ["vp9.webm", "vp9.mkv", "vp9.mp4"] {
            let source = "testsrc2=s=64x64:r=25:d=0.2";
            let args = ["-f", "lavfi", "-i", source, "-pix_fmt", pixels, "-c:v", "libvpx-vp9"];
            let more = ["-profile:v", profile, "-deadline", "realtime", "-cpu-used", "8"];
            let Some(file) = ffmpeg(name, &[&args[..], &more].concat()) else { return };
            for want in WANTS {
                let (got_depth, got_chroma, _) = probed(&file, want, Caps::default());
                assert_eq!((got_depth, got_chroma), (depth, chroma), "{name} {pixels} {want:?}");
            }
        }
    }
}
