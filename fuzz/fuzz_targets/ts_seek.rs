//! `tsdemux` stamps behind seeks over clock breaks, against the read from the start.
//! See `src/ts_seek.rs`. It checks logic, `cargo fuzz run -s none` runs it seven times as fast.
#![no_main]
// Fuzz target, not an element. libfuzzer's macro opens files.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| profluens_fuzz::ts_seek::fuzz(input));
