//! `mp4demux` pulled, pushed and sought against one linear push. See `src/alike.rs`.
#![no_main]
// Fuzz target, not an element. libfuzzer's macro opens files.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;
use profluens_fuzz::alike;

#[global_allocator]
static HEAP: profluens_sim::corrupt::Tracking = profluens_sim::corrupt::Tracking;

fuzz_target!(|input: &[u8]| alike::fuzz(input, &alike::MP4));
