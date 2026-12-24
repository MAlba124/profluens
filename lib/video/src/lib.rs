//! POD video format descriptions and typed views over the opaque buffer, plus the
//! test video elements and the shared software decoder shell ([`decoder`]).
//! It also holds the colour and HDR metadata of a video stream, HDR10+ and Dolby Vision
//! included ([`color`], [`side`]).
//! TODO(milestone 5+): frame views feeding the hand-written VP8/VP9/AV1 codecs.

#![allow(dead_code)]

pub mod av1;
/// Outside semver, for the tests and the fuzz target.
#[doc(hidden)]
pub mod bits;
pub mod carry;
pub mod chain;
pub mod color;
pub mod decoder;
pub mod dovi;
pub mod emit;
pub mod fixed;
pub mod format;
pub mod frame;
pub mod geometry;
pub mod gpuframe;
pub mod h26x;
pub mod hdr10plus;
pub mod keys;
pub mod parse;
pub mod props;
pub mod qos;
pub mod rpu;
pub mod side;
mod simd;
pub mod sink;
pub mod stand;
pub mod t35;
pub mod testsrc;
pub mod vp9;

pub use color::StreamColor;
pub use dovi::DoviConfig;
pub use format::{
    FAMILY, FIELD_FPS, FIELD_HEIGHT, FIELD_PIXFMT, FIELD_WIDTH, PixelFormat, PixelFormats,
    RAW_ANY_OFFER, VideoFormat,
};
pub use frame::{VideoFrameMut, VideoFrameRef};
pub use geometry::{
    Crop, PlaneGeometry, frame_size, plane_count, plane_geometries, plane_geometry, plane_offset,
};
pub use parse::RawVideoParse;
pub use side::FrameMeta;
pub use sink::{VideoCkSink, VideoCkSinkStats, VideoRender};
pub use testsrc::{VideoTestSrc, frame_pattern_byte};

use profluens_core::element::Element;
use profluens_registry::Registry;

/// Register this crate's elements for name-based construction.
pub fn register(registry: &mut Registry) {
    registry.register(VideoTestSrc::new(props::DEFAULT_FORMAT, 0, 90).desc());
    registry.register(RawVideoParse::new(props::DEFAULT_FORMAT).desc());
    registry.register(VideoCkSink::new_element().desc());
}
