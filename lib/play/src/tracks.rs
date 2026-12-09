//! Media track metadata shared between `gapless` timeline tracking and `player`.

use profluens_probe::TrackKind;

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
    pub rotation: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub frame_ns: u64,
}
