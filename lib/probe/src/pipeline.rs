// The caller's open file goes to the source element, once per run.
#![allow(clippy::disallowed_types, clippy::disallowed_methods)]

use std::fmt;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use profluens_containers::avi::AviDemux;
use profluens_containers::bare::BareSrc;
use profluens_containers::flv::FlvDemux;
use profluens_containers::mkv::MkvDemux;
use profluens_containers::mp4::{Limits, Mp4Demux, Mp4Reader};
use profluens_containers::ogg::OggDemux;
use profluens_containers::ps::PsDemux;
use profluens_containers::tsdemux::TsDemux;
use profluens_core::error::Error;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::memory::EXACT_MAX;
use profluens_core::pipeline::Pipeline;
use profluens_core_elements::io::FileSrc;

use crate::parts::Index;
use crate::{Kind, Opened, TrackDesc, TrackKind};

/// The bytes a demuxer's buffers may hold at once. An intra coded 4K frame of 10 MB stalls the
/// default 8 MB. A Matroska or MP4 sample past the pool's sized budget goes out in a buffer of
/// its own, see [`demuxer_with`].
pub const DEMUX_BYTES: u64 = 64 << 20;
const POOL_SLOT: usize = 128 << 10;
/// Buffers out at once. A sink holding a window of small frames read ahead, 20 ms audio for a
/// few seconds, took all of 64 and left the demuxer none for its next read, the bytes bound
/// the memory.
const POOL_SLOTS: u32 = 1024;

/// What [`demuxer`] refuses.
#[derive(Clone, Debug)]
pub enum BuildError {
    /// No demuxer is built here for the container, or the open carries no head for it.
    Unsupported(Kind),
    Pipeline(Error),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::Unsupported(k) => write!(f, "no demuxer for {}", k.label()),
            BuildError::Pipeline(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for BuildError {}

impl From<Error> for BuildError {
    fn from(e: Error) -> Self {
        BuildError::Pipeline(e)
    }
}

/// Where a track comes out of the demuxer, a stream to select or a pad that is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    Stream(u32),
    Pad(SrcPad),
}

impl Out {
    /// The src pad, the stream selected.
    pub fn pad(self, p: &mut Pipeline, demux: ElementId) -> Result<SrcPad, Error> {
        match self {
            Out::Stream(i) => p.select(demux, i),
            Out::Pad(pad) => Ok(pad),
        }
    }
}

/// `filesrc ! demuxer` for `opened`, or the `baresrc` that reads a bare file itself for a decoder
/// (see [`BareSrc::for_decoder`]), the element the tracks come out of. The demuxer starts from the
/// head, the Cues, the idx1 index, the MP4 tables and the duration the open read, so it reads
/// and folds none of them, a Matroska one parses no head. A `held` Matroska or MP4 demuxer reads
/// nothing until the seek that follows its start.
pub fn demuxer(
    pipeline: &mut Pipeline,
    file: File,
    path: &Path,
    opened: &Opened,
    held: bool,
) -> Result<ElementId, BuildError> {
    demuxer_with(pipeline, file, path, opened, held, EXACT_MAX)
}

/// [`demuxer`] whose Matroska or MP4 demuxer puts a sample past the pool's sized budget in a
/// buffer of its own of at most `exact_max` bytes, [`EXACT_MAX`] at most. One past it is dropped
/// with a warning and its track's next buffer marked a discontinuity.
pub fn demuxer_with(
    pipeline: &mut Pipeline,
    file: File,
    path: &Path,
    opened: &Opened,
    held: bool,
    exact_max: usize,
) -> Result<ElementId, BuildError> {
    if let (kind, Index::Bare(head)) = (opened.kind, &opened.index.0)
        && kind.is_elementary()
    {
        return Ok(pipeline.add(BareSrc::new(file, (**head).clone(), opened.len).for_decoder()));
    }
    let (demux, input) = add_container_demuxer(pipeline, opened, held, exact_max)?;
    let hold_src = held && matches!(opened.kind, Kind::Mkv | Kind::Mp4);
    link(pipeline, file, path, demux, input, hold_src)?;
    Ok(demux)
}

/// Links a caller-provided byte source element (`bytes` offer on `src_pad`) into the matching
/// container demuxer for `opened`.
///
/// - A bare or elementary file returns [`BuildError::Unsupported`], only [`demuxer_with`] builds
///   its `baresrc`.
/// - `held` holds only the demuxer. A held caller holds its own source, or the source reads from
///   byte 0 for nothing.
/// - The Matroska and MP4 demuxers pull byte ranges, so the source must answer pulls at any offset,
///   not only push from the start.
pub fn demuxer_from_source(
    pipeline: &mut Pipeline,
    src_id: ElementId,
    src_pad: SrcPad,
    opened: &Opened,
    held: bool,
    exact_max: usize,
) -> Result<ElementId, BuildError> {
    let (demux, input) = add_container_demuxer(pipeline, opened, held, exact_max)?;
    pipeline.link(src_id.src(src_pad), demux.sink(input))?;
    pipeline.set_element_pool_bytes(demux, POOL_SLOT, POOL_SLOTS, DEMUX_BYTES);
    Ok(demux)
}

fn add_container_demuxer(
    pipeline: &mut Pipeline,
    opened: &Opened,
    held: bool,
    exact_max: usize,
) -> Result<(ElementId, SinkPad), BuildError> {
    let (demux, input) = match (opened.kind, &opened.index.0) {
        (Kind::Mkv, index) => {
            let built = match index {
                Index::Mkv(parsed) => MkvDemux::with_parsed(Arc::clone(parsed)),
                _ => MkvDemux::with_shared_head(Arc::clone(&opened.head)),
            };
            // tags and chapters come from the open, attachments have no user
            let mut built = built.without_extras().with_len(opened.len).exact_max(exact_max);
            if held {
                built = built.with_held_start();
            }
            (pipeline.add(built), MkvDemux::IN)
        }
        (Kind::Mp4, Index::Mp4(tables)) => {
            let limits = Limits { file_len: Some(opened.len), ..Limits::default() };
            let mut built = Mp4Demux::resolved(Mp4Reader::shared(Arc::clone(tables)))
                .limits(limits)
                .exact_max(exact_max);
            if held {
                built = built.with_held_start();
            }
            (pipeline.add(built), Mp4Demux::IN)
        }
        (Kind::Mp4, _) => {
            let limits = Limits { file_len: Some(opened.len), ..Limits::default() };
            let mut built = Mp4Demux::new(opened.head.to_vec()).limits(limits).exact_max(exact_max);
            if held {
                built = built.with_held_start();
            }
            (pipeline.add(built), Mp4Demux::IN)
        }
        (Kind::Avi, index) => {
            let mut built = AviDemux::new(opened.head.to_vec()).with_len(Some(opened.len));
            if let Index::Avi(ix) = index {
                built = built.with_index(Arc::clone(ix));
            }
            // the VOL the open read past the header, the demuxer sends it ahead of each start. A
            // head without one leaves the demuxer what it finds itself
            let vols = opened.tracks.iter().filter(|track| track.family == "mpeg4/asp");
            for (track, vol) in vols.filter_map(|track| {
                Some((track, profluens_containers::avi::vol_prefix(opened.codec_head(track))?))
            }) {
                built = built.with_codec_head(track.stream as usize, vol.to_vec());
            }
            (pipeline.add(built), AviDemux::IN)
        }
        (Kind::Ogg, _) => {
            let mut built = OggDemux::with_len(Some(opened.len)).with_head(opened.head.to_vec());
            if opened.duration_ns > 0 {
                built = built.with_duration(opened.duration_ns);
            }
            (pipeline.add(built), OggDemux::IN)
        }
        (Kind::Flv, _) => {
            (pipeline.add(FlvDemux::new(opened.head.to_vec()).with_len(opened.len)), FlvDemux::IN)
        }
        (Kind::Ts, _) => {
            let built = TsDemux::new(opened.head.to_vec())
                .with_len(opened.len)
                .with_duration(opened.duration_ns);
            (pipeline.add(built), TsDemux::IN)
        }
        (Kind::Ps, _) => {
            let built = PsDemux::new(opened.head.to_vec());
            let built = match opened.duration_ns {
                0 => built.with_len(Some(opened.len)),
                ns => built.with_duration(opened.len, ns),
            };
            (pipeline.add(built), PsDemux::IN)
        }
        (kind, _) => return Err(BuildError::Unsupported(kind)),
    };
    Ok((demux, input))
}

fn link(
    p: &mut Pipeline,
    file: File,
    path: &Path,
    demux: ElementId,
    input: SinkPad,
    held: bool,
) -> Result<(), BuildError> {
    let mut file_src = FileSrc::from_file(file, path);
    if held {
        file_src = file_src.with_held_start();
    }
    let src = p.add(file_src);
    p.link(src.src(FileSrc::OUT), demux.sink(input))?;
    p.set_element_pool_bytes(demux, POOL_SLOT, POOL_SLOTS, DEMUX_BYTES);
    Ok(())
}

/// The number at the end of a stream's name behind `prefix`, read in `radix`.
fn named(name: &str, prefix: &str, radix: u32) -> Option<u64> {
    u64::from_str_radix(name.strip_prefix(prefix)?, radix).ok()
}

/// Where `t` comes out of `demux` once prerolled. Matroska and MP4 name streams by the track
/// number, Ogg by the serial, FLV by the kind, a transport stream by the PID, a program stream by
/// its stream id and sub-stream, AVI has a pad per stream ordinal, `baresrc` its one pad.
pub fn route(p: &Pipeline, demux: ElementId, o: &Opened, t: &TrackDesc) -> Option<Out> {
    let streams = p.streams(demux);
    let find = |prefix: &str, radix: u32, want: u64| {
        let at = streams.iter().position(|s| named(&s.name, prefix, radix) == Some(want));
        at.map(|i| Out::Stream(i as u32))
    };
    match o.kind {
        Kind::Mkv | Kind::Mp4 => find("src_track", 10, u64::from(t.id)),
        Kind::Ogg | Kind::Ps => find("src_", 16, u64::from(t.stream)),
        Kind::Ts => find("src_", 10, u64::from(t.stream)),
        Kind::Flv => {
            let name = match t.kind {
                TrackKind::Video => "src_video",
                TrackKind::Audio => "src_audio",
                _ => return None,
            };
            let at = streams.iter().position(|s| &*s.name == name)?;
            Some(Out::Stream(at as u32))
        }
        Kind::Avi => p.src_pad(demux, &format!("src_stream{}", t.stream)).ok().map(Out::Pad),
        k if k.is_elementary() => (t.id == 1).then_some(Out::Pad(BareSrc::OUT)),
        _ => None,
    }
}
