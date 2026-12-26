#![allow(clippy::disallowed_methods)]

use super::*;
use profluens_containers::mpegts::psi::stream_info;

fn movie(handlers: &[&[u8; 4]]) -> Vec<u8> {
    let boxed = |kind: &[u8; 4], body: Vec<u8>| {
        [&(8 + body.len() as u32).to_be_bytes()[..], kind, &body].concat()
    };
    let trak = |handler: &&[u8; 4]| {
        let hdlr = boxed(b"hdlr", [&[0; 8][..], *handler, &[0; 13]].concat());
        boxed(b"trak", boxed(b"mdia", hdlr))
    };
    boxed(b"moov", handlers.iter().flat_map(trak).collect())
}

#[test]
fn a_movie_has_sound_when_any_track_s_handler_says_so() {
    for (name, handlers, sound) in [
        ("a sound track behind a picture", &[b"vide", b"soun"][..], true),
        ("a timecode track", &[b"vide", b"tmcd"], false),
        ("no track", &[], false),
    ] {
        assert_eq!(mp4_has_sound(&movie(handlers)), sound, "{name}");
    }
    assert!(!mp4_has_sound(&[]));
}

#[test]
fn a_transport_stream_type_is_sound_unless_it_says_otherwise() {
    const KLV: &[u8] = b"\x05\x04KLVA";
    let cases = [
        ("LATM", 0, 0x11, &[][..], true),
        ("private data", 0, 0x06, &[], true),
        ("private data of KLV", 0, 0x06, KLV, false),
        ("metadata", 0, 0x15, &[], false),
        ("0x90 of a camera", 0, 0x90, &[], true),
        ("0x90 on a Blu-ray", HDMV, 0x90, &[], false),
        ("0x86 on a Blu-ray", HDMV, 0x86, &[], true),
        ("0x86 of SCTE 35", CUEI, 0x86, &[], false),
    ];
    for (name, program, stream_type, descriptors, sound) in cases {
        let stream = stream_info(stream_type, 0x101, descriptors);
        assert_eq!(ts_stream_may_be_sound(program, &stream), sound, "{name}");
    }
}
