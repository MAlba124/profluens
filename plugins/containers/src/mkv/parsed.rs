//! The head before the first Cluster parsed once, for every demuxer over one file.

use std::sync::Arc;

use crate::mkv::cues::Cues;
use crate::mkv::ebml::{ReadError, id};
use crate::mkv::error::DemuxError;
use crate::mkv::native;
use crate::mkv::reader::{
    MatroskaReader, SeekHeadInfo, Track, parse_seek_head, seek_head_pos, tracks_bytes,
};
use crate::mkv::tags::{SegmentIndex, index_second, index_segment, second_seek_head};

/// The reader takes the head in pieces, so an element it skips, attached fonts as a rule, is
/// never copied into it.
const PIECE: usize = 64 << 10;

/// What a Matroska head states and where the rest of the Segment's metadata lies, with the Cues
/// once read. Parsed once at open and shared by the demuxer of every run, so none parses the head
/// again or holds a copy of it.
#[derive(Clone, Debug, Default)]
pub struct Parsed {
    /// By the CodecID and head their codec has of its own, whatever way the file names it.
    pub tracks: Vec<Track>,
    /// Nanoseconds a tick, the TimestampScale.
    pub tick: u64,
    pub duration_ns: Option<u64>,
    /// The front SeekHead, with the Cues of a second one read. None without a Segment.
    pub seek_head: Option<SeekHeadInfo>,
    /// Where the Tags, Attachments and Chapters lie, the head's own or its SeekHead's.
    pub index: Option<SegmentIndex>,
    /// The Segment's end, None for an unknown size.
    pub segment_end: Option<u64>,
    /// Damage in the head that was read past, the last and where it was.
    pub damage: Option<(u64, ReadError)>,
    /// The head's length unless whoever read the head walked to the Cluster past a cut.
    pub first_cluster: u64,
    /// Every track's CuePoints, empty when not read or absent.
    pub cues: Arc<Cues>,
    /// Where the Cues were read, None for none.
    pub cued_at: Option<u64>,
    /// The muxer is one known to cue every caption, see `cues_every_caption` in index.rs.
    pub cues_captions: bool,
}

impl Parsed {
    /// The head before the first Cluster, or one cut short of it after Tracks.
    pub fn of(head: &[u8]) -> Result<Parsed, DemuxError> {
        Parsed::of_parts(head, &[])
    }

    /// [`Parsed::of`] with the second SeekHead, the Info and the Tracks a head lacks in `behind`,
    /// whole elements read where its SeekHead puts them behind the Clusters (RFC 9559 sections
    /// 6.1 and 6.3), the SeekHead first.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn of_parts(head: &[u8], behind: &[u8]) -> Result<Parsed, DemuxError> {
        let mut r = MatroskaReader::new();
        for piece in head.chunks(PIECE) {
            r.push(piece).map_err(DemuxError::Header)?;
        }
        // what the end of the head is told as takes its place
        let ahead = r.take_damage().map(|cause| (r.damage_at(), cause));
        for piece in behind.chunks(PIECE) {
            r.push(piece).map_err(DemuxError::Header)?;
        }
        r.finish().map_err(DemuxError::Header)?;
        if !r.tracks_ready() {
            return Err(DemuxError::TracksIncomplete);
        }
        let tick = r.timestamp_scale();
        let mut seek_head =
            parse_seek_head(head).map(|sh| SeekHeadInfo { timestamp_scale: tick, ..sh });
        let mut index = index_segment(head);
        if let (Some(sh), Some(second)) = (seek_head.as_mut(), second_seek_head(behind)) {
            sh.cues_pos = sh.cues_pos.or(seek_head_pos(second, id::CUES));
            sh.next_head = None;
        }
        if let Some(index) = index.as_mut() {
            index_second(behind, index);
        }
        let (first_cluster, segment_end) = crate::mkv::index::head_bounds(head);
        let damage_at = r.damage_at();
        let damage = r.take_damage().filter(|_| damage_at < head.len() as u64);
        let damage = damage.map(|cause| (damage_at, cause)).or(ahead);
        Ok(Parsed {
            tracks: r.tracks().iter().map(native::own).collect(),
            tick,
            duration_ns: r.duration_ns(),
            seek_head,
            index,
            segment_end,
            damage,
            first_cluster,
            cues: Arc::default(),
            cued_at: None,
            cues_captions: crate::mkv::index::cues_every_caption(head),
        })
    }

    /// The head ended at `at` with damage and not with its first Cluster, no size ahead of there is
    /// relied on.
    pub fn behind_damage(&mut self, at: u64) {
        self.segment_end = None;
        // the walk meets that of a first Cluster not found
        if self.first_cluster > at {
            self.damage = Some((at, ReadError::Malformed("no Matroska element at this level")));
        }
    }

    /// Absolute, a Segment Position of the front SeekHead.
    fn at(&self, pos: impl Fn(&SeekHeadInfo) -> Option<u64>) -> Option<u64> {
        let sh = self.seek_head.as_ref()?;
        pos(sh).map(|p| sh.segment_data_start.saturating_add(p))
    }

    /// Where the front SeekHead or the second one puts the Cues.
    pub fn cues_pos(&self) -> Option<u64> {
        self.at(|sh| sh.cues_pos)
    }

    /// Where the front SeekHead puts a SeekHead past the head, None once that was read.
    pub fn next_head(&self) -> Option<u64> {
        self.at(|sh| sh.next_head)
    }

    pub fn segment_data_start(&self) -> u64 {
        self.seek_head.map_or(0, |sh| sh.segment_data_start)
    }

    /// About the heap it holds, the Cues and the tracks' strings and codec heads.
    pub fn bytes(&self) -> usize {
        self.cues.bytes() + tracks_bytes(&self.tracks)
    }
}
