//! `flvdemux` played by `profluens_fuzz`, pushed, since it pulls no ranges, with seeks.
//! See `src/rig.rs`.
#![no_main]
// Fuzz target, not an element. libfuzzer's macro opens files.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;

#[global_allocator]
static HEAP: profluens_sim::corrupt::Tracking = profluens_sim::corrupt::Tracking;

fuzz_target!(|input: &[u8]| profluens_fuzz::fuzz(input, &profluens_fuzz::flv::TARGET));
