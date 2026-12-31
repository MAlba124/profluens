//! `ogg`, a hand-written Ogg container (RFC 3533) reader, writer, tag scanner and elements.

#![deny(unsafe_code)]

#[cfg(feature = "ogg_demux")]
pub mod chain;
#[cfg(feature = "ogg_demux")]
pub mod comment;
pub mod crc;
pub mod duration;
#[cfg(any(feature = "ogg_demux", feature = "ogg_mux"))]
pub mod element;
pub mod ident;
#[cfg(feature = "ogg_mux")]
pub mod mux_multi;
pub mod page;
#[cfg(feature = "ogg_demux")]
pub mod reader;
#[cfg(feature = "ogg_demux")]
pub mod seek;
#[cfg(feature = "ogg_demux")]
pub mod streams;
#[cfg(feature = "ogg_mux")]
pub mod writer;

#[cfg(feature = "ogg_demux")]
pub use chain::{ChainScan, Link, Links};
#[cfg(feature = "ogg_demux")]
pub use comment::{
    PictureBlocks, flac_channel_mask, parse_comment_body, parse_comment_body_lossy,
    parse_opus_tags, parse_vorbis_comments, picture_blocks,
};
pub use crc::{Crc32, crc32};
pub use duration::OPUS_GRANULE_RATE;
#[cfg(feature = "ogg_demux")]
pub use duration::{
    GranuleClock, OGG_TAIL_FIRST, OGG_TAIL_LEN, granule_clock, last_granule, opus_duration_ns,
    stream_duration_ns, vorbis_duration_ns,
};
#[cfg(any(feature = "ogg_demux", feature = "ogg_mux"))]
pub use element::DEFAULT_SERIAL;
#[cfg(feature = "ogg_mux")]
pub use element::OggMux;
#[cfg(feature = "ogg_demux")]
pub use element::{DemuxError, OggDemux};
pub use ident::{
    EMITS, Mapping, OpusHead, SPEEX_MAGIC, SpeexHead, TheoraIdent, VorbisBlocks, VorbisIdent,
    flac_frame_number, flac_frame_samples, opus_packet_samples, parse_flac_ident, parse_opus_head,
    parse_speex_head, parse_theora_ident, parse_vorbis_ident, speex_packet_samples,
};
#[cfg(feature = "ogg_mux")]
pub use mux_multi::{MuxError, OggMuxN};

use profluens_registry::{Elements, Registry};

pub static ELEMENTS: Elements = &[
    #[cfg(feature = "ogg_demux")]
    &element::DEMUX_DESC,
    #[cfg(feature = "ogg_mux")]
    &element::MUX_DESC,
    #[cfg(feature = "ogg_mux")]
    &mux_multi::DESC,
];

/// Register this crate's elements for name-based construction.
pub fn register(registry: &mut Registry) {
    registry.register_all(ELEMENTS);
}
pub use page::{
    CAPTURE_PATTERN, GRANULE_NONE, HEADER_FIXED_LEN, MAX_PAGE_SIZE, MAX_SEGMENTS, PageError,
    PageHeader, STREAM_STRUCTURE_VERSION, flags as header_flags, page_crc, write_page,
};
#[cfg(feature = "ogg_demux")]
pub use reader::{OggReader, Packet, demux_all};
#[cfg(feature = "ogg_demux")]
pub use streams::{HeadStream, scan_head};
#[cfg(feature = "ogg_mux")]
pub use writer::{OggWriter, WriteError, mux_packets};
