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
//! - `ogg_mux`: the Ogg muxers and writer, turns on `mkv_mux`.
//! - `ps_demux`: the MPEG program stream demuxer.
//! - `ts_demux`: the MPEG-TS demuxer.

#![deny(unsafe_code)]

#[cfg(feature = "avi_demux")]
pub mod avi;
#[cfg(feature = "bare_demux")]
pub mod bare;
#[cfg(feature = "flv_demux")]
pub mod flv;
#[cfg(any(feature = "avi_demux", feature = "mkv_demux"))]
mod fourcc;
#[cfg(any(feature = "ps_demux", feature = "ts_demux"))]
mod hunt;
/// Outside semver, for the tests.
#[cfg(any(feature = "mkv_demux", feature = "mp4_demux"))]
#[doc(hidden)]
pub mod inflate;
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
#[cfg(any(feature = "mkv_demux", feature = "ogg_demux", feature = "ogg_mux"))]
pub mod ogg;
#[cfg(feature = "ps_demux")]
pub mod ps;
#[cfg(any(feature = "avi_demux", feature = "mkv_demux", feature = "mp4_demux"))]
pub mod retime;
#[cfg(any(feature = "mkv_mux", feature = "ogg_mux"))]
mod spill;
#[cfg(any(feature = "ps_demux", feature = "ts_demux"))]
pub mod tsdemux;
#[cfg(any(feature = "flv_demux", feature = "ps_demux", feature = "ts_demux"))]
mod unread;

/// `captions` ascending by time, those of one time in the order given.
// Cold path, once per index.
#[cfg(any(feature = "mkv_demux", feature = "mp4_demux"))]
#[allow(clippy::disallowed_methods)]
fn captions_by_time(
    captions: &[profluens_core::pipeline::Caption],
) -> Vec<profluens_core::pipeline::Caption> {
    let mut order: Vec<(u64, u64)> = captions.iter().map(|c| c.time_ns).zip(0..).collect();
    order.sort_unstable();
    order.iter().map(|&(_, n)| captions[n as usize]).collect()
}

#[cfg(all(test, any(feature = "mkv_demux", feature = "mp4_demux")))]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use profluens_core::pipeline::Caption;

    #[test]
    fn captions_of_one_time_keep_the_order_given() {
        let caption = |n: u32| Caption {
            stream: n,
            time_ns: u64::from(n * 7 % 5),
            end_ns: u64::from(n) + 9,
            byte: u64::from(100 - n),
        };
        let given: Vec<Caption> = (0..100).map(caption).collect();
        let mut want = given.clone();
        want.sort_by_key(|c| c.time_ns);
        assert_eq!(super::captions_by_time(&given), want);
        assert!(super::captions_by_time(&[]).is_empty());
    }
}
