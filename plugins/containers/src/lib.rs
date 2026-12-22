//! The container formats of profluens, one module each: the AVI, FLV, MPEG program stream and
//! MPEG-TS demuxers, the Matroska, MP4 and Ogg muxers and demuxers, and audio files with no
//! container. [`mpegts`] is the sans-IO transport stream parser and [`mp3`] reads the tags and
//! the seek index of a bare MP3.
//!
//! Features, all on by default:
//!
//! - `avi_demux`: the AVI demuxer.
//! - `bare_demux`: audio files with no container, FLAC, MPEG audio, ADTS AAC, AC-3, DTS and WAV.
//! - `flv_demux`: the FLV demuxer.
//! - `mkv_demux`: the Matroska demuxer, its reader and the tag, chapter and cue readers.
//! - `mkv_mux`: the Matroska muxers and writer.
//! - `mp4_demux`: the MP4 demuxer, its reader and the tag and chapter readers.
//! - `mp4_mux`: the MP4 muxer and writer, turns on `mkv_mux`.
//! - `ogg_demux`: the Ogg demuxer and reader.
//! - `ogg_mux`: the Ogg muxers and writer.
//! - `ps_demux`: the MPEG program stream demuxer.
//! - `ts_demux`: the MPEG-TS demuxer.

#![deny(unsafe_code)]

#[cfg(feature = "avi_demux")]
pub mod avi;
#[cfg(feature = "bare_demux")]
pub mod bare;
#[cfg(feature = "flv_demux")]
pub mod flv;
#[cfg(any(
    feature = "mkv_demux",
    feature = "mkv_mux",
    feature = "flv_demux",
    feature = "mp4_demux"
))]
pub mod mkv;
#[cfg(any(feature = "bare_demux", feature = "mp4_demux"))]
pub mod mp3;
#[cfg(any(feature = "mp4_demux", feature = "mp4_mux"))]
pub mod mp4;
#[cfg(any(feature = "ps_demux", feature = "ts_demux"))]
pub mod mpegts;
#[cfg(any(feature = "ogg_demux", feature = "ogg_mux"))]
pub mod ogg;
#[cfg(feature = "ps_demux")]
pub mod ps;
#[cfg(any(feature = "ps_demux", feature = "ts_demux"))]
pub mod tsdemux;
#[cfg(any(feature = "flv_demux", feature = "ps_demux", feature = "ts_demux"))]
mod unread;
