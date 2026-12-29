//! `inflate` against `miniz_oxide`, on raw deflate, on zlib streams and on what
//! `miniz_oxide` packs. Input is a knob octet, two octets of the output limit, then the data.
#![no_main]
// Fuzz target, not an element. libfuzzer's macro opens files.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;
use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};
use profluens_containers::inflate::{adler32, zlib_inflate};
use profluens_containers::mkv::InflateError;

/// What lies in the buffer before a frame, never touched nor referred back to.
const DIRT: [u8; 7] = [0xA5; 7];

/// Whether ours refuses a lone code of more than one bit. They take it, zlib does not either.
fn lone_code(own: &Result<Vec<u8>, InflateError>) -> bool {
    matches!(own, Err(InflateError::Codes("literal and length code" | "distance code")))
}

/// Ours into a clean buffer and into a dirty one, which must agree.
fn ours(stream: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    let (mut clean, mut dirty) = (Vec::new(), DIRT.to_vec());
    let read = zlib_inflate(stream, &mut clean, limit);
    let again = zlib_inflate(stream, &mut dirty, limit);
    assert_eq!(read, again, "the buffer's past decides");
    assert!(dirty.starts_with(&DIRT) && dirty[DIRT.len()..] == clean, "the outputs differ");
    assert!(clean.len() <= limit, "{} octets past the limit {limit}", clean.len());
    read.map(|()| clean)
}

/// Theirs on raw deflate or a zlib stream, with the octets read.
fn theirs(stream: &[u8], limit: usize, flags: u32) -> (TINFLStatus, usize, Vec<u8>) {
    let mut out = vec![0; limit];
    let flags = flags | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
    let mut state = DecompressorOxide::new();
    let (status, read, written) = decompress(&mut state, stream, &mut out, 0, flags);
    out.truncate(written);
    (status, read, out)
}

/// `stream` in a zlib header and a checksum.
fn wrapped(stream: &[u8], checksum: u32) -> Vec<u8> {
    [&[0x78, 0x01], stream, &checksum.to_be_bytes()].concat()
}

fn raw(stream: &[u8], limit: usize) {
    let (status, read, out) = theirs(stream, limit, 0);
    if status == TINFLStatus::Done {
        let sound = wrapped(&stream[..read], adler32(&out));
        let own = ours(&sound, limit);
        if !lone_code(&own) {
            assert_eq!(own, Ok(out), "a stream they read");
        }
        let spoilt = wrapped(&stream[..read], adler32(b"another"));
        let _ = ours(&spoilt, limit).inspect(|out| assert_eq!(adler32(out), adler32(b"another")));
        return;
    }
    // the checksum is looked at once the stream was read to its end
    let read = ours(&wrapped(stream, 0), limit);
    assert!(!matches!(read, Ok(_) | Err(InflateError::Checksum)), "they say {status:?}");
}

fn zlib(stream: &[u8], limit: usize) {
    let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER;
    let (mut status, read, out) = theirs(stream, limit, flags);
    // built for fuzzing theirs takes any checksum
    if status == TINFLStatus::Done && !stream[..read].ends_with(&adler32(&out).to_be_bytes()) {
        status = TINFLStatus::Adler32Mismatch;
    }
    match ours(stream, limit) {
        Ok(read) => assert!(status == TINFLStatus::Done && read == out, "they say {status:?}"),
        own if lone_code(&own) => {}
        Err(error) => assert_ne!(status, TINFLStatus::Done, "ours says {error}"),
    }
}

fn round_trip(data: &[u8], level: u8) {
    let packed = compress_to_vec_zlib(data, level);
    assert_eq!(ours(&packed, data.len()).as_deref(), Ok(data));
    if let Some(short) = data.len().checked_sub(1) {
        assert_eq!(ours(&packed, short), Err(InflateError::TooLarge { limit: short }));
    }
    for cut in [0, packed.len() / 2, packed.len() - 1] {
        assert_eq!(ours(&packed[..cut], data.len()), Err(InflateError::Truncated), "cut at {cut}");
    }
}

fuzz_target!(|input: &[u8]| {
    let Some((&[knob, low, high], data)) = input.split_first_chunk() else { return };
    let limit = usize::from(u16::from_le_bytes([low, high]));
    match knob & 3 {
        0 | 1 => raw(data, limit),
        2 => zlib(data, limit),
        _ => round_trip(data, (knob >> 2) % 11),
    }
});
