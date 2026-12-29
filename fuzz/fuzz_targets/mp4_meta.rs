//! The MP4 metadata and codec parsers. See `src/meta/mp4.rs`.
#![no_main]
// Fuzz target, not an element. libfuzzer's macro opens files.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| profluens_fuzz::meta::mp4::fuzz(input));
