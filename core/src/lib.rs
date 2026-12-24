//! The core of profluens: elements, pads, formats, buffers, the scheduler and the pipeline.
//!
//! # Features
//!
//! - `harness` turns on the `harness` module, a threadless rig that drives one element, and the
//!   stepped scheduler hooks the workspace's tests use. It is test support for the workspace's own
//!   crates, outside semver, and may change in any release.

// unsafe only in audited modules (memory, ring, publish, scratch), which opt in locally.
#![deny(unsafe_code)]

pub mod batch;
pub mod buffer;
pub mod bus;
pub mod clock;
pub mod codec;
pub mod command;
pub mod counters;
pub mod couple;
pub mod ctx;
pub mod element;
pub mod error;
pub mod event;
pub mod feedback;
pub mod fetch;
pub mod format;
#[cfg(feature = "harness")]
pub mod harness;
mod home;
pub mod id;
pub mod io;
pub mod language;
pub mod level;
pub mod log;
pub mod memory;
pub mod pipeline;
pub mod props;
pub mod publish;
pub mod pull;
pub mod rate;
pub mod ring;
#[cfg(feature = "harness")]
pub mod sched;
#[cfg(not(feature = "harness"))]
pub(crate) mod sched;
pub mod scratch;
pub(crate) mod seeker;
pub(crate) mod slots;
pub(crate) mod solve;
pub(crate) mod station;
pub mod time;
pub(crate) mod timeline;
pub mod topology;
pub mod weave;
