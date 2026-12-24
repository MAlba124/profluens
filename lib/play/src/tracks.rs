//! Media track metadata and selection shared between `gapless` timeline tracking and `player`.

pub use profluens_probe::{Crop, TrackKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackInfo {
    pub id: u32,
    pub kind: TrackKind,
    pub family: &'static str,
    pub language: String,
    pub title: String,
    pub default: bool,
    pub forced: bool,
    pub width: u32,
    pub height: u32,
    /// Cut off the decoded picture before it is turned and shown, the frames still have it.
    pub crop: Crop,
    pub rotation: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub frame_ns: u64,
}

/// Normalized chapter marker for an opened media item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChapterInfo {
    pub start_ns: u64,
    pub end_ns: Option<u64>,
    pub title: String,
    pub language: String,
}

/// Caller preference for selecting a track of one kind when opening media.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackChoice {
    #[default]
    Auto,
    Off,
    Id(u32),
}

/// Requested track choices for video, audio, and subtitle streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackSelection {
    pub video: TrackChoice,
    pub audio: TrackChoice,
    pub subtitle: TrackChoice,
}

/// Track identifiers actually attached to the running playback pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectedTracks {
    pub video: Option<u32>,
    pub audio: Option<u32>,
    pub subtitle: Option<u32>,
}
