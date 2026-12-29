//! The codec headers a demuxer, a repackager or a decoder reads. A bit reader and writer, Annex
//! B and length prefixed NAL units, the H.264 and H.265 parameter set and slice header parsers,
//! the VUI colour, the avcC, hvcC and av1C records, the AV1 bit reader and sequence header, the
//! start of a random access point, the levels an encoder states, the bounded list the slice header
//! parsers fill, the AAC AudioSpecificConfig, the MPEG audio frame header, the MPEG video
//! start codes, the codec head a decoder opens with, the H.264 field pictures that make a frame,
//! the leading pictures a decoder drops and the units that show no picture.
//!
//! Depends on profluens-video, and through it on profluens-core, for four things. The SPS parsers
//! state their colour as a [`profluens_video::color::StreamColor`], [`annexb`] re-exports
//! profluens-video's start code search, [`fixed`] its bounded list, and AV1 is read over the OBU
//! walk of [`profluens_video::av1`]. Nothing here takes part in a pipeline.

pub mod ac3;
pub mod adts;
pub mod annexb;
pub mod asc;
pub mod av1;
pub mod bits;
pub mod color;
pub mod config;
pub mod dts;
pub mod fields;
#[cfg(any(test, feature = "fixture"))]
#[doc(hidden)]
pub mod fixture;
pub mod flac;
pub mod h264parse;
pub mod h265parse;
pub mod head;
pub mod leading;
pub mod level;
pub mod mpeg;
pub mod mpeg_audio;
pub mod opus;
mod param_sets;
pub mod prefixed;
pub mod rap;
pub mod record;
pub mod shown;

pub use profluens_video::fixed;
