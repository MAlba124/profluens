//! `bare`, audio files with no container, native FLAC, MPEG audio, ADTS AAC, AC-3, E-AC-3,
//! DTS and the PCM of a WAV file. Opening reads the head and the tail, a [`Reader`] finds the
//! frames as a session reads forward and seeks on them, `baresrc` puts them out a frame per
//! buffer. Tags are left to the caller, the opener hands back the tag bytes it read on the way.
//! The opener and the reader are fetch machines, the caller does the reads.

#![deny(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::too_many_lines
)]
#![warn(clippy::excessive_nesting)]

pub mod element;
pub mod fixture;
pub mod head;
pub mod reader;
pub mod sync;

pub use element::{BareSrc, BareSrcError};
pub use head::{BareHead, BareKind, Codec, OpenAt, RawTags};
pub use profluens_codec_parsers::flac;
pub use reader::{NextAt, Reader, SeekAt, Unit};
pub use sync::SyncKind;

use profluens_core::fetch::FileError;
use profluens_registry::{Elements, Registry};
use std::fmt;

/// Everything an opener or a reader refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareError {
    /// No stream of the kind the file was opened as.
    NoStreams,
    /// A stream of a form not carried.
    Unsupported(&'static str),
    /// A codec head that does not parse.
    BadHead(&'static str),
    /// Past a size the reader holds.
    TooLarge,
    /// The file is broken at a byte offset.
    Malformed(u64),
    /// The caller's read failed.
    Io(std::io::ErrorKind),
}

impl From<FileError<BareError>> for BareError {
    fn from(e: FileError<BareError>) -> Self {
        match e {
            FileError::Fetch(e) => e,
            FileError::Io { kind, .. } => BareError::Io(kind),
        }
    }
}

impl fmt::Display for BareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BareError::NoStreams => write!(f, "no streams"),
            BareError::Unsupported(what) => write!(f, "unsupported {what}"),
            BareError::BadHead(fam) => write!(f, "bad {fam} head"),
            BareError::TooLarge => write!(f, "too large"),
            BareError::Malformed(at) => write!(f, "malformed at byte {at}"),
            BareError::Io(k) => write!(f, "read failed, {k}"),
        }
    }
}

impl std::error::Error for BareError {}

pub static ELEMENTS: Elements = &[&element::REGISTRY_DESC];

/// Register this crate's elements for name-based lookup.
pub fn register(registry: &mut Registry) {
    registry.register(&element::REGISTRY_DESC);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn register_exposes_the_source() {
        let mut reg = Registry::new();
        register(&mut reg);
        assert_eq!(reg.names(), vec!["baresrc"]);
        let d = reg.get("baresrc").unwrap();
        assert!(d.make_default.is_none(), "baresrc needs the file and its head");
        assert_eq!(d.srcs[0].offers.len(), 7, "flac, mp3, aac, ac3, eac3, dts and pcm");
    }
}
