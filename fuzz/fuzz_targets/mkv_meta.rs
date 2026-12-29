//! The Matroska metadata and codec parsers. See `src/meta/mkv.rs`.
#![no_main]
// Fuzz target, not an element. libfuzzer's macro opens files.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| profluens_fuzz::meta::mkv::fuzz(input));
