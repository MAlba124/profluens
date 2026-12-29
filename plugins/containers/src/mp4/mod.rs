//! `mp4`, a hand-written ISO-BMFF (ISO/IEC 14496-12) MP4 demuxer and muxer.
//! Spec editions behind the section citations are recorded in `spec/mp4/NOTES.md`.

#![deny(unsafe_code)]

/// Outside semver, for the tests.
#[doc(hidden)]
pub mod boxes;
#[cfg(feature = "mp4_demux")]
pub mod chapters;
#[cfg(feature = "mp4_mux")]
pub mod cmaf;
#[cfg(feature = "mp4_demux")]
pub mod cmov;
pub mod codec;
#[cfg(feature = "mp4_demux")]
pub mod edit;
#[cfg(feature = "mp4_demux")]
pub mod element;
#[cfg(feature = "mp4_mux")]
pub mod es;
#[cfg(all(test, feature = "mp4_demux"))]
mod flat;
#[cfg(feature = "mp4_demux")]
pub mod frag;
#[cfg(feature = "mp4_demux")]
pub mod ilst;
#[cfg(feature = "mp4_demux")]
mod list;
#[cfg(feature = "mp4_demux")]
mod look;
#[cfg(feature = "mp4_mux")]
pub mod mux;
#[cfg(feature = "mp4_demux")]
pub(crate) mod pull;
#[cfg(feature = "mp4_demux")]
pub mod reader;
#[cfg(feature = "mp4_demux")]
mod stbl;
pub mod writer;

pub use boxes::{BoxError, FourCc};
#[cfg(feature = "mp4_demux")]
pub use cmov::{MAX_MOOV, plain_head, plain_moov};
pub use codec::{SampleEntry, family_for};
#[cfg(feature = "mp4_demux")]
pub use element::{EMITS, Mp4Demux};
#[cfg(feature = "mp4_demux")]
pub use ilst::{MoovExtent, Mp4Props, locate_moov, parse_moov_tags, props_from_moov};
#[cfg(feature = "mp4_mux")]
pub use mux::{Mode, Mp4Mux};
#[cfg(feature = "mp4_demux")]
#[doc(hidden)]
pub use reader::Keyed;
#[cfg(feature = "mp4_demux")]
pub use reader::{
    Limits, Mp4Error, Mp4Reader, ResolvedSample, Restart, Sample, SampleId, SamplePayload, Samples,
    Tables, Track, TrackKind, TrackSkipped, Unnamed,
};

use profluens_registry::{Elements, Registry};

pub static ELEMENTS: Elements = &[
    #[cfg(feature = "mp4_demux")]
    &element::DEMUX_DESC,
    #[cfg(feature = "mp4_mux")]
    &mux::DESC,
];

/// Registers `mp4demux` and `mp4mux`. Only `mp4mux` is constructible by name, `Mp4Demux`
/// needs the file head through `moov`.
pub fn register(registry: &mut Registry) {
    registry.register_all(ELEMENTS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "mp4_demux")]
    #[test]
    fn emits_is_every_src_offer_family() {
        for o in &element::DEMUX_SRC_OFFERS {
            assert!(o.family == "bytes" || EMITS.contains(&o.family), "{}", o.family);
        }
        for (i, f) in EMITS.iter().enumerate() {
            assert!(element::DEMUX_SRC_OFFERS.iter().any(|o| o.family == *f), "{f} not offered");
            assert!(!EMITS[i + 1..].contains(f), "{f} twice");
        }
    }

    #[test]
    fn sample_entries_agree_with_the_fourcc_table() {
        // mp4a and mp4v wait on the esds, the rest `mp4` does not read yet.
        for &(family, cc) in &profluens_core::codec::FOURCCS {
            let read = family_for(cc);
            assert!(read == family || read == "bytes", "{family}: {read}");
        }
    }

    #[cfg(all(feature = "mp4_demux", feature = "mp4_mux"))]
    #[test]
    fn register_exposes_the_demuxer_and_the_muxer() {
        let mut reg = Registry::new();
        register(&mut reg);
        assert_eq!(reg.names(), vec!["mp4demux", "mp4mux"], "both descriptors registered");
        assert!(
            reg.get("mp4demux").unwrap().make_default.is_none(),
            "mp4demux not name-constructible"
        );
        assert!(reg.get("mp4mux").unwrap().make_default.is_some(), "mp4mux name-constructible");
    }
}
