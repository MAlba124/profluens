//! Typed failures of the Matroska elements, carried on `Error::ElementFailed` as [`MkvError`].

use std::fmt;

#[cfg(feature = "mkv_demux")]
use crate::inflate::InflateError;
#[cfg(feature = "mkv_demux")]
use crate::mkv::codec::ReframeError;
use crate::mkv::ebml::ReadError;
#[cfg(feature = "mkv_demux")]
use crate::mkv::encoding::Refusal;
#[cfg(feature = "mkv_mux")]
use crate::mkv::writer::WriteError;
#[cfg(feature = "mkv_mux")]
use profluens_codec_parsers::config::ConfigError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MkvError {
    #[cfg(feature = "mkv_demux")]
    Demux(DemuxError),
    #[cfg(feature = "mkv_mux")]
    Mux(MuxError),
    #[cfg(feature = "mkv_mux")]
    MuxN(MuxError),
}

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DemuxError {
    Header(ReadError),
    TracksIncomplete,
    Parse(ReadError),
    /// Damage inside the Segment at stream offset `at`, skipped to the next Cluster.
    Damaged {
        at: u64,
        cause: ReadError,
    },
    FrameDropped {
        track: u64,
        cause: ReframeError,
    },
    Undecoded {
        track: u64,
        cause: InflateError,
    },
    TrackRefused {
        track: u64,
        codec: Box<str>,
        why: Refusal,
    },
    /// An AVC or HEVC track whose record does not parse and whose blocks are told neither length
    /// prefixed nor Annex B, or stop reading as the framing they were told by. Its blocks drop.
    Unframed {
        track: u64,
    },
    /// The file of `len` octets ends ahead of the end `stated` of its Segment.
    CutShort {
        stated: u64,
        len: u64,
    },
}

#[cfg(feature = "mkv_mux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MuxError {
    FlacMagic,
    FlacHeadShort {
        len: usize,
    },
    FlacHeadTooLarge {
        len: usize,
    },
    FlacNotStreamInfo {
        block_type: u8,
    },
    FlacZeroRate,
    FlacHeadSplit {
        head: usize,
        buffered: usize,
    },
    ConfigRecord {
        version: Option<u8>,
    },
    Config(ConfigError),
    AacConfigShort {
        len: usize,
    },
    DataBeforeFormat,
    VideoSizeMissing,
    AacParamsMissing,
    /// An Opus lane of more than two channels led with no OpusHead, whose stream mapping only
    /// the encoder knows.
    OpusHeadMissing {
        channels: u32,
    },
    UnsupportedFamily {
        family: Box<str>,
    },
    /// A later announcement or codec head of `track` that its written TrackEntry contradicts.
    FormatChangeAfterHeader {
        track: u64,
        change: HeaderChange,
    },
    FormatChangeUnattributed,
    PrebufferFull {
        buffers: usize,
        bytes: usize,
        waiting: SinkPads,
    },
    TracksDropped {
        pads: SinkPads,
    },
    NoSinkLinked,
    LinkedCount {
        expected: usize,
        linked: usize,
    },
    /// The length-prefixed copy of a picture on `track`, `len` bytes, was refused. Leaving it
    /// out would break the pictures after it, so the run fails.
    PictureCopyRefused {
        track: u64,
        len: usize,
    },
}

/// What a track's stream changed of what its TrackEntry states.
#[cfg(feature = "mkv_mux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderChange {
    Codec {
        from: Box<str>,
        to: Box<str>,
    },
    Width {
        from: i64,
        to: i64,
    },
    Height {
        from: i64,
        to: i64,
    },
    SampleRate {
        from: i64,
        to: i64,
    },
    Channels {
        from: i64,
        to: i64,
    },
    CodecDelay {
        from: i64,
        to: i64,
    },
    Colour,
    /// Octet lengths of the written CodecPrivate and of the head that differs from it.
    CodecPrivate {
        from: usize,
        to: usize,
    },
}

#[cfg(feature = "mkv_mux")]
impl fmt::Display for HeaderChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderChange::Codec { from, to } => write!(f, "codec from {from} to {to}"),
            HeaderChange::Width { from, to } => write!(f, "width from {from} to {to}"),
            HeaderChange::Height { from, to } => write!(f, "height from {from} to {to}"),
            HeaderChange::SampleRate { from, to } => write!(f, "sample rate from {from} to {to}"),
            HeaderChange::Channels { from, to } => write!(f, "channels from {from} to {to}"),
            HeaderChange::CodecDelay { from, to } => write!(f, "codec delay from {from} to {to}"),
            HeaderChange::Colour => f.write_str("colour"),
            HeaderChange::CodecPrivate { from, to } => {
                write!(f, "codec head from the {from} octet CodecPrivate to another of {to}")
            }
        }
    }
}

/// A set of `mkvmuxn` sink pads. Bit `i` is `sink_i`.
#[cfg(feature = "mkv_mux")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkPads(pub u8);

#[cfg(feature = "mkv_mux")]
impl SinkPads {
    pub fn insert(&mut self, pad: u32) {
        debug_assert!(pad < 8, "mkvmuxn has sink_0..sink_7");
        self.0 |= 1u8 << (pad & 7);
    }

    pub fn contains(self, pad: u32) -> bool {
        pad < 8 && self.0 & (1u8 << pad) != 0
    }

    pub fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[cfg(feature = "mkv_mux")]
impl fmt::Display for SinkPads {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for pad in (0..8).filter(|p| self.contains(*p)) {
            if !first {
                f.write_str(", ")?;
            }
            first = false;
            write!(f, "sink_{pad}")?;
        }
        Ok(())
    }
}

impl fmt::Display for MkvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "mkv_demux")]
            MkvError::Demux(e) => write!(f, "mkvdemux: {e}"),
            #[cfg(feature = "mkv_mux")]
            MkvError::Mux(e) => write!(f, "mkvmux: {e}"),
            #[cfg(feature = "mkv_mux")]
            MkvError::MuxN(e) => write!(f, "mkvmuxn: {e}"),
        }
    }
}

#[cfg(feature = "mkv_demux")]
impl fmt::Display for DemuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DemuxError::Header(e) => write!(f, "header parse failed, {e}"),
            DemuxError::TracksIncomplete => f.write_str(
                "constructor header does not contain a complete Tracks element, pass more \
                 of the stream head (through the first Cluster)",
            ),
            DemuxError::Parse(e) => write!(f, "parse error, {e}"),
            DemuxError::Damaged { at, cause } => {
                write!(f, "skipping damaged data at octet {at}, {cause}")
            }
            DemuxError::FrameDropped { track, cause } => {
                write!(f, "dropping malformed frame on track {track}, {cause}")
            }
            DemuxError::Undecoded { track, cause } => {
                write!(
                    f,
                    "dropping frame on track {track} whose content encoding does not undo, {cause}"
                )
            }
            DemuxError::TrackRefused { track, codec, why } => {
                write!(f, "track {track} ({codec}) is {why} and cannot be read")
            }
            DemuxError::CutShort { stated, len } => write!(
                f,
                "the file is cut short, it ends at octet {len} and its Segment at {stated}"
            ),
            DemuxError::Unframed { track } => write!(
                f,
                "track {track} has no configuration record and its blocks read as no one framing, \
                 they are dropped"
            ),
        }
    }
}

#[cfg(feature = "mkv_mux")]
impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MuxError::FlacMagic => f.write_str("announced flac stream does not start with fLaC"),
            MuxError::FlacHeadShort { len } => {
                write!(f, "flac head of {len} bytes is too short for STREAMINFO")
            }
            MuxError::FlacHeadTooLarge { len } => {
                write!(f, "flac head reached {len} bytes with no last metadata block")
            }
            MuxError::FlacNotStreamInfo { block_type } => {
                write!(f, "first flac metadata block is type {block_type}, not STREAMINFO")
            }
            MuxError::FlacZeroRate => f.write_str("STREAMINFO sample rate is zero"),
            MuxError::FlacHeadSplit { head, buffered } => write!(
                f,
                "flac head not on a buffer boundary ({head} byte head, {buffered} buffered)"
            ),
            MuxError::ConfigRecord { version: Some(v) } => write!(
                f,
                "leading buffer is not an avcC/hvcC record (configurationVersion {v}, not 1)"
            ),
            MuxError::ConfigRecord { version: None } => {
                f.write_str("leading buffer is not an avcC/hvcC record (empty)")
            }
            MuxError::Config(e) => {
                write!(f, "the CodecPrivate could not be built from the stream, {e}")
            }
            MuxError::AacConfigShort { len } => write!(
                f,
                "leading aac buffer of {len} bytes is too short to be an AudioSpecificConfig"
            ),
            MuxError::DataBeforeFormat => f.write_str(
                "data before any format announcement, a caps-driven muxer cannot guess its \
                 codec (use MkvMux::with_track for bare byte streams)",
            ),
            MuxError::VideoSizeMissing => f.write_str("video announcement without width/height"),
            MuxError::OpusHeadMissing { channels } => write!(
                f,
                "opus lane of {channels} channels without a leading OpusHead, a synthesized \
                 head maps at most two"
            ),
            MuxError::AacParamsMissing => f.write_str("aac announcement without rate/channels"),
            MuxError::UnsupportedFamily { family } => write!(
                f,
                "cannot remux family '{family}' (av1 needs an av1C CodecPrivate, for \
                 h264/h265 use the demuxer's passthrough mode, which announces h264/avcc \
                 or h265/hvcc)"
            ),
            MuxError::FormatChangeAfterHeader { track, change } => write!(
                f,
                "track {track} changed its {change} mid-stream, which cannot be muxed (a \
                 track is fixed once its TrackEntry is built)"
            ),
            MuxError::FormatChangeUnattributed => f.write_str(
                "cannot attribute a FormatChange to any linked sink pad (no awaiting pad's \
                 negotiated format matches the announcement)",
            ),
            MuxError::PrebufferFull { buffers, bytes, waiting } => write!(
                f,
                "{buffers} buffers / {bytes} bytes queued but pad(s) {waiting} never \
                 announced a format, the header needs every linked track (unlink dead \
                 pads or fix the upstream announcement)"
            ),
            MuxError::TracksDropped { pads } => write!(
                f,
                "pad(s) {pads} never announced a format, their tracks are dropped from the \
                 finalized file"
            ),
            MuxError::NoSinkLinked => f.write_str("no sink pad linked (link sink_0..sink_{n-1})"),
            MuxError::LinkedCount { expected, linked } => {
                write!(f, "constructed for {expected} track(s) but {linked} sink pad(s) are linked")
            }
            MuxError::PictureCopyRefused { track, len } => write!(
                f,
                "the {len} byte length-prefixed copy of a picture on track {track} was refused, \
                 the pictures after it would not decode without it"
            ),
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Incomplete => f.write_str("element incomplete, more bytes needed"),
            ReadError::VintTooLong => f.write_str("VINT wider than 8 octets"),
            ReadError::Malformed(what) => write!(f, "malformed, {what}"),
        }
    }
}

#[cfg(feature = "mkv_mux")]
impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::UnknownTrack(n) => write!(f, "frame for undeclared track {n}"),
            WriteError::HeaderNotWritten => f.write_str("frame before the header was written"),
            WriteError::BadTracks => f.write_str("no tracks, or a duplicate or zero track number"),
        }
    }
}

impl std::error::Error for MkvError {}
#[cfg(feature = "mkv_demux")]
impl std::error::Error for DemuxError {}
#[cfg(feature = "mkv_mux")]
impl std::error::Error for MuxError {}
#[cfg(feature = "mkv_mux")]
impl std::error::Error for HeaderChange {}
impl std::error::Error for ReadError {}
#[cfg(feature = "mkv_mux")]
impl std::error::Error for WriteError {}

#[cfg(all(test, feature = "mkv_demux", feature = "mkv_mux"))]
mod tests {
    use super::*;

    #[test]
    fn sink_pads_render_by_name() {
        let mut pads = SinkPads::default();
        assert!(pads.is_empty());
        pads.insert(1);
        pads.insert(3);
        assert!(pads.contains(1) && pads.contains(3) && !pads.contains(0));
        assert_eq!(pads.len(), 2);
        assert_eq!(format!("{pads}"), "sink_1, sink_3");
    }

    #[test]
    fn the_element_names_its_own_failures() {
        let e = MuxError::LinkedCount { expected: 2, linked: 1 };
        assert_eq!(
            format!("{}", MkvError::MuxN(e.clone())),
            "mkvmuxn: constructed for 2 track(s) but 1 sink pad(s) are linked"
        );
        assert!(format!("{}", MkvError::Mux(e)).starts_with("mkvmux: "));
        let d = DemuxError::FrameDropped { track: 2, cause: ReframeError::Truncated("NAL length") };
        assert_eq!(
            format!("{}", MkvError::Demux(d)),
            "mkvdemux: dropping malformed frame on track 2, truncated, NAL length"
        );
    }

    #[test]
    fn every_message_is_one_plain_line() {
        let waiting = SinkPads(0b10);
        let all = [
            MuxError::FlacMagic,
            MuxError::FlacHeadShort { len: 9 },
            MuxError::FlacNotStreamInfo { block_type: 4 },
            MuxError::FlacZeroRate,
            MuxError::FlacHeadSplit { head: 42, buffered: 100 },
            MuxError::ConfigRecord { version: Some(0) },
            MuxError::ConfigRecord { version: None },
            MuxError::AacConfigShort { len: 1 },
            MuxError::Config(ConfigError::NoSps),
            MuxError::DataBeforeFormat,
            MuxError::VideoSizeMissing,
            MuxError::AacParamsMissing,
            MuxError::UnsupportedFamily { family: "av1".into() },
            MuxError::FormatChangeAfterHeader {
                track: 1,
                change: HeaderChange::Width { from: 320, to: 640 },
            },
            MuxError::FormatChangeAfterHeader {
                track: 2,
                change: HeaderChange::CodecPrivate { from: 30, to: 31 },
            },
            MuxError::FormatChangeUnattributed,
            MuxError::PrebufferFull { buffers: 4096, bytes: 1 << 20, waiting },
            MuxError::TracksDropped { pads: waiting },
            MuxError::NoSinkLinked,
            MuxError::LinkedCount { expected: 2, linked: 1 },
        ];
        for e in all {
            let s = format!("{}", MkvError::MuxN(e));
            assert!(!s.contains('\n') && !s.contains('\u{2014}'), "{s}");
            assert!(!s.ends_with(' ') && s.len() > "mkvmuxn: ".len(), "{s}");
        }
        let s = format!("{}", MuxError::PrebufferFull { buffers: 4096, bytes: 77, waiting });
        for n in ["4096 buffers", "77 bytes", "sink_1", "never announced"] {
            assert!(s.contains(n), "{s:?} should mention {n:?}");
        }
    }
}
