//! The parts of [`crate::Index`], [`crate::Meta`] and [`crate::Chapters`]. Outside semver, for
//! pf-tags and the tests, they change with the containers pf-open opens. pf-tags depends on one
//! exact pf-open version, and every pf-open release is followed by a pf-tags release.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use crate::Span;

/// What each run's demuxer takes instead of reading it again.
#[derive(Clone, Default)]
pub enum Index {
    #[default]
    None,
    /// The head parsed, its tracks and where the rest lies, with every track's CuePoints, empty
    /// when not read or absent. The demuxer of each run parses none of it again.
    Mkv(Arc<pf_mkv::Parsed>),
    Avi(Arc<pf_avi::AviIndex>),
    Bare(Arc<pf_bare::BareHead>),
    /// The MP4 tracks and sample tables, the demuxer of each run reads these.
    Mp4(Arc<pf_mp4::Tables>),
}

impl fmt::Debug for Index {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Index::None => f.write_str("None"),
            Index::Mkv(p) => f
                .debug_struct("Mkv")
                .field("first_cluster", &p.first_cluster)
                .field("cues", &p.cues.len())
                .field("at", &p.cued_at)
                .finish(),
            Index::Avi(i) => f.debug_struct("Avi").field("whole", &i.whole).finish(),
            Index::Bare(h) => f.debug_tuple("Bare").field(h).finish(),
            Index::Mp4(t) => f.debug_tuple("Mp4").field(t).finish(),
        }
    }
}

/// The tag bytes an open read, for `pf_tags::of`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Meta {
    #[default]
    None,
    Mkv(pf_mkv::walk::Meta),
    /// A FLAC file's blocks, an MPEG audio or ADTS file's ID3 and APE tags or a WAV file's INFO.
    Bare {
        raw: pf_bare::RawTags,
        flac: bool,
        /// A WAV file's `LIST INFO` chunk behind its form, from before or behind the data, in
        /// [`crate::Opened::arena`].
        info: Span,
    },
    /// The `moov` box in [`crate::Opened::head`].
    Moov(Range<usize>),
    /// The Vorbis comment body of the first stream that has one, in [`crate::Opened::arena`].
    Ogg(Span),
}

/// Chapter-only bytes read when [`crate::Want::chapters`] is set without [`crate::Want::meta`], for
/// `pf_tags::chapters`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Chapters {
    #[default]
    None,
    Mkv {
        chapters: Vec<u8>,
        tags: Vec<u8>,
    },
    /// The `moov` box in [`crate::Opened::head`].
    Moov(Range<usize>),
    /// The Vorbis comment body of the first Ogg stream that has one, in [`crate::Opened::arena`].
    Ogg(Span),
    /// Vorbis comment blocks of a FLAC file, picture blocks dropped.
    Flac(Vec<Vec<u8>>),
}
