//! Writes track 1 reframed as `MkvDemux` would, for external inspection.
//!     cargo run --release -p profluens-containers --example mkv_dump_track -- IN.mkv OUT.bin
//! [max_frames]

// A test's own fixtures and sockets, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use profluens_codec_parsers::record::nal_head_from_config;
use profluens_containers::mkv::MatroskaReader;
use profluens_containers::mkv::codec::{Reframer, family_for};
use std::io::{Read, Write};

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(input), Some(output)) = (args.next(), args.next()) else {
        eprintln!("usage: dump_track IN.mkv OUT.bin [max_frames]");
        std::process::exit(2);
    };
    let max_frames: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);

    let mut reader = MatroskaReader::new();
    let mut file = std::fs::File::open(&input).expect("open input");
    let mut out = std::fs::File::create(&output).expect("create output");
    let mut chunk = vec![0u8; 256 * 1024];

    let mut reframer: Option<Reframer> = None;
    let mut wrote_head = false;
    let mut frames = 0usize;
    let mut dropped = 0usize;
    let mut reframe_buf: Vec<u8> = Vec::new();

    'outer: loop {
        let n = file.read(&mut chunk).expect("read");
        if n == 0 {
            break;
        }
        reader.push(&chunk[..n]).expect("parse");
        while let Some(frame) = reader.next_frame() {
            if frame.track_number != 1 {
                continue;
            }
            if reframer.is_none() {
                let track = reader
                    .tracks()
                    .iter()
                    .find(|t| t.track_number == 1)
                    .expect("track 1 discovered")
                    .clone();
                let family = family_for(&track.codec_id);
                eprintln!(
                    "track 1: codec_id={} family={} codec_private={} bytes",
                    track.codec_id,
                    family,
                    track.codec_private.len()
                );
                let rf = match track.codec_id.as_str() {
                    "V_MPEG4/ISO/AVC" | "V_MPEGH/ISO/HEVC" => {
                        let is_hevc = track.codec_id == "V_MPEGH/ISO/HEVC";
                        match nal_head_from_config(&track.codec_private, is_hevc) {
                            Ok((head, length_size)) => {
                                eprintln!(
                                    "config record OK: head={} bytes, nal length_size={length_size}",
                                    head.len()
                                );
                                out.write_all(&head).unwrap();
                                wrote_head = true;
                                Reframer::Nal { length_size }
                            }
                            Err(e) => {
                                eprintln!("config record FAILED ({e:?}) - passthrough fallback");
                                Reframer::Passthrough
                            }
                        }
                    }
                    _ => Reframer::Passthrough,
                };
                reframer = Some(rf);
            }
            match reframer.as_ref().unwrap().reframe_into(&frame.data, &mut reframe_buf) {
                Ok(bytes) => {
                    out.write_all(bytes).unwrap();
                    frames += 1;
                }
                Err(e) => {
                    dropped += 1;
                    if dropped <= 3 {
                        eprintln!("frame {} reframe FAILED: {e:?}", frames + dropped);
                    }
                }
            }
            if frames >= max_frames {
                break 'outer;
            }
        }
    }
    eprintln!("wrote {frames} frames ({dropped} dropped), head={wrote_head}");
}
