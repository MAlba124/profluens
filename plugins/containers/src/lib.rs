//! The container formats of profluens, one module each: the AVI, FLV, MPEG program stream and
//! MPEG-TS demuxers, the Matroska, MP4 and Ogg muxers and demuxers, and audio files with no
//! container. [`mpegts`] is the sans-IO transport stream parser and [`mp3`] reads the tags and
//! the seek index of a bare MP3.

#![deny(unsafe_code)]

pub mod avi;
pub mod bare;
pub mod flv;
pub mod mkv;
pub mod mp3;
pub mod mp4;
pub mod mpegts;
pub mod ogg;
pub mod ps;
pub mod tsdemux;
