use std::fmt;
use std::path::PathBuf;

use profluens_core::command::CommandError;
use profluens_core::error::Error as CoreError;
use profluens_core::time::Timestamp;
use profluens_probe::pipeline::BuildError;
use profluens_probe::{OpenError, TrackKind};

use crate::gapless::ItemId;
use crate::rebuffer::RebufferConfigError;

#[derive(Debug)]
pub enum PlayError {
    FileOpen {
        path: PathBuf,
        source: std::io::Error,
    },
    Open(OpenError),
    Build(BuildError),
    Core(CoreError),
    Command(CommandError),
    InvalidRebufferConfig(RebufferConfigError),
    UnsupportedCodec {
        kind: TrackKind,
        family: &'static str,
    },
    NoPlayableTracks,
    InvalidRate(f64),
    InvalidGain(f32),
    Unseekable,
    TooLate,
    /// Target falls inside an item whose demuxer was already spliced out for the next track.
    ItemLeft {
        item_id: ItemId,
        target: Timestamp,
    },
    GaplessUnsupported,
    FileFetch {
        offset: u64,
        len: usize,
        kind: std::io::ErrorKind,
    },
    ThreadSpawn(std::io::Error),
    RunPanicked,
}

impl fmt::Display for PlayError {
    fn fmt(&self, fmt_out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlayError::FileOpen { path, source } => {
                write!(fmt_out, "failed to open {} ({source})", path.display())
            }
            PlayError::Open(err) => write!(fmt_out, "open error ({err})"),
            PlayError::Build(err) => write!(fmt_out, "demuxer build error ({err})"),
            PlayError::Core(err) => write!(fmt_out, "pipeline error ({err})"),
            PlayError::Command(err) => write!(fmt_out, "control error ({err})"),
            PlayError::InvalidRebufferConfig(err) => {
                write!(fmt_out, "invalid rebuffer config ({err})")
            }
            PlayError::UnsupportedCodec { kind, family } => {
                write!(fmt_out, "unsupported {kind:?} codec {family}")
            }
            PlayError::NoPlayableTracks => fmt_out.write_str("media has no playable tracks"),
            PlayError::InvalidRate(rate) => write!(fmt_out, "invalid playback rate {rate}"),
            PlayError::InvalidGain(gain) => write!(fmt_out, "invalid audio gain {gain}"),
            PlayError::Unseekable => fmt_out.write_str("stream is not seekable"),
            PlayError::TooLate => fmt_out.write_str("current item already ended before queue_next"),
            PlayError::ItemLeft { item_id, target } => write!(
                fmt_out,
                "item {} already left pipeline before seek target {:?}",
                item_id.0, target
            ),
            PlayError::GaplessUnsupported => {
                fmt_out.write_str("gapless queueing is unsupported on custom pipelines")
            }
            PlayError::FileFetch { offset, len, kind } => {
                write!(fmt_out, "file header fetch failed at {offset} ({len} bytes, {kind:?})")
            }
            PlayError::ThreadSpawn(err) => write!(fmt_out, "failed to spawn run thread ({err})"),
            PlayError::RunPanicked => fmt_out.write_str("pipeline run thread panicked"),
        }
    }
}

impl std::error::Error for PlayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PlayError::ThreadSpawn(err) => Some(err),
            PlayError::FileOpen { source, .. } => Some(source),
            PlayError::Open(err) => Some(err),
            PlayError::Build(err) => Some(err),
            PlayError::Core(err) => Some(err),
            PlayError::Command(err) => Some(err),
            PlayError::InvalidRebufferConfig(err) => Some(err),
            _ => None,
        }
    }
}

impl From<RebufferConfigError> for PlayError {
    fn from(err: RebufferConfigError) -> Self {
        PlayError::InvalidRebufferConfig(err)
    }
}

impl From<OpenError> for PlayError {
    fn from(err: OpenError) -> Self {
        PlayError::Open(err)
    }
}

impl From<BuildError> for PlayError {
    fn from(err: BuildError) -> Self {
        PlayError::Build(err)
    }
}

impl From<CoreError> for PlayError {
    fn from(err: CoreError) -> Self {
        PlayError::Core(err)
    }
}

impl From<CommandError> for PlayError {
    fn from(err: CommandError) -> Self {
        PlayError::Command(err)
    }
}
