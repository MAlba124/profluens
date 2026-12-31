//! Hand-written Matroska (RFC 9559) and EBML (RFC 8794) muxer and demuxer for profluens,
//! with no container or codec dependencies. The RFCs are checked in under `spec/mkv/`.

#![deny(unsafe_code)]

pub mod codec;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
mod color_map;
#[cfg(feature = "mkv_mux")]
pub(crate) mod config;
#[cfg(feature = "mkv_demux")]
pub(crate) mod cued;
#[cfg(feature = "mkv_demux")]
pub mod cues;
#[cfg(feature = "mkv_mux")]
pub(crate) mod drain;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
pub mod ebml;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
pub mod element;
#[cfg(feature = "mkv_demux")]
pub mod encoding;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
pub mod error;
#[cfg(feature = "mkv_demux")]
pub mod extras;
#[cfg(feature = "mkv_demux")]
mod false_keys;
#[cfg(feature = "mkv_demux")]
pub mod index;
#[cfg(feature = "mkv_demux")]
pub mod key;
#[cfg(feature = "mkv_demux")]
mod lasts;
#[cfg(feature = "mkv_mux")]
pub mod mux_multi;
mod native;
#[cfg(feature = "mkv_demux")]
pub mod parsed;
#[cfg(feature = "mkv_demux")]
pub(crate) mod pull;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
pub mod reader;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
mod restate;
#[cfg(feature = "mkv_demux")]
mod sought;
#[cfg(feature = "mkv_demux")]
pub mod tags;
/// Outside semver, for the probe.
#[cfg(feature = "mkv_demux")]
#[doc(hidden)]
pub mod top;
#[cfg(feature = "mkv_demux")]
pub mod walk;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux", feature = "mp4_demux"))]
pub mod writer;

pub use codec::{
    EMITS, Lead, ReframeError, Reframer, family_for, is_audio_family, is_video_family,
    stored_family,
};
#[cfg(feature = "mkv_demux")]
pub use codec::{lead_of, track_family, track_offers};
#[cfg(feature = "mkv_demux")]
pub use cues::{Cues, TrackView};
#[cfg(feature = "mkv_demux")]
pub use element::MkvDemux;
#[cfg(feature = "mkv_mux")]
pub use element::MkvMux;

#[cfg(feature = "mkv_demux")]
pub fn track_colour(track: &Track) -> profluens_video::color::StreamColor {
    color_map::colour_of(track)
}
#[cfg(feature = "mkv_demux")]
pub use crate::inflate::InflateError;
#[cfg(feature = "mkv_demux")]
pub use encoding::{Coding, Refusal};
#[cfg(feature = "mkv_demux")]
pub use error::DemuxError;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
pub use error::MkvError;
#[cfg(feature = "mkv_mux")]
pub use error::{HeaderChange, MuxError, SinkPads};
#[cfg(feature = "mkv_demux")]
pub use extras::{
    Attachment, Chapter, ChapterTagTitle, ChapterTitle, Chapters, Edition, Extras, MkvExtras,
    chapter_tag_titles, parse_attachments, parse_chapters,
};
#[cfg(feature = "mkv_mux")]
pub use mux_multi::MkvMuxN;
#[cfg(feature = "mkv_demux")]
pub use parsed::Parsed;
#[cfg(feature = "mkv_demux")]
pub use reader::{
    Cue, CueIndex, CuesAt, Frame, MatroskaReader, PTS_NONE, SeekHeadInfo, Track, parse_seek_head,
};
#[cfg(feature = "mkv_demux")]
#[doc(hidden)]
pub use reader::{Scan, cluster_timestamp, parse_cue_tracks, parse_cues};
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux", feature = "mp4_demux"))]
pub use writer::CLUSTER_BYTES_MAX;
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
pub use writer::DEFAULT_TIMESTAMP_SCALE;
#[cfg(feature = "mkv_mux")]
pub use writer::{
    APP_NAME, AudioConfig, CLUSTER_BLOCKS_MAX, ColourConfig, MatroskaWriter, MuxOut, MuxPiece,
    TrackConfig, VideoConfig, WriteError,
};

use profluens_registry::{Elements, Registry};

pub static ELEMENTS: Elements = &[
    #[cfg(feature = "mkv_mux")]
    &element::MUX_DESC,
    #[cfg(feature = "mkv_mux")]
    &mux_multi::MUXN_DESC,
    #[cfg(feature = "mkv_demux")]
    &element::DEMUX_DESC,
];

/// Register this crate's elements by name. `mkvdemux` has no default since it needs the header
/// bytes.
pub fn register(registry: &mut Registry) {
    registry.register_all(ELEMENTS);
}

#[cfg(all(test, feature = "mkv_demux", feature = "mkv_mux"))]
mod tests {
    use super::*;

    #[test]
    fn register_exposes_both_elements() {
        let mut reg = Registry::new();
        register(&mut reg);
        assert_eq!(
            reg.names(),
            vec!["mkvdemux", "mkvmux", "mkvmuxn"],
            "all descriptors registered"
        );
        assert!(
            reg.get("mkvmux").unwrap().make_default.is_some(),
            "mkvmux is name-constructible (caps-driven default)"
        );
        assert!(
            reg.get("mkvmuxn").unwrap().make_default.is_some(),
            "mkvmuxn is name-constructible (caps-driven default)"
        );
        assert!(
            reg.get("mkvdemux").unwrap().make_default.is_none(),
            "mkvdemux not name-constructible"
        );
    }
}
