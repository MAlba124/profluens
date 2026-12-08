//! The codec headers a demuxer or a repackager reads, with no pipeline dependency. A bit
//! reader and writer, Annex B and length prefixed NAL units, the H.264 and H.265 parameter sets
//! and the avcC, hvcC and av1C records, the start of a random access point, the levels an
//! encoder states, the bounded list the slice header parsers fill, and the AAC
//! AudioSpecificConfig.

pub mod annexb;
pub mod asc;
pub mod bits;
pub mod config;
pub mod fixed;
pub mod level;
pub mod prefixed;
pub mod rap;
pub mod record;
