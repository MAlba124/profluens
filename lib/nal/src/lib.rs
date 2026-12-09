//! The codec headers a demuxer, a repackager or a decoder reads. A bit reader and writer, Annex
//! B and length prefixed NAL units, the H.264 and H.265 parameter set and slice header parsers,
//! the VUI colour, the avcC, hvcC and av1C records, the start of a random access point, the
//! levels an encoder states, the bounded list the slice header parsers fill, and the AAC
//! AudioSpecificConfig.
//!
//! Depends on profluens-color, and through it on profluens-core, for two things. The SPS parsers
//! state their colour as a [`profluens_color::color::StreamColor`], and [`annexb::start_code`] is
//! profluens-color's start code search re-exported. Nothing here takes part in a pipeline.

pub mod annexb;
pub mod asc;
pub mod bits;
pub mod color;
pub mod config;
pub mod fixed;
pub mod h264parse;
pub mod h265parse;
pub mod level;
pub mod prefixed;
pub mod rap;
pub mod record;
