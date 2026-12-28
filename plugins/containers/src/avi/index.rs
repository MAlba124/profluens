//! The seek index `avidemux` publishes from `idx1`.

use std::collections::VecDeque;

use profluens_core::feedback::Bitrate;
use profluens_core::pipeline::{Index, IndexEntry};
use profluens_core::rate::{self, ByteRate};
use profluens_core::time::Timestamp;

use crate::avi::codec;
use crate::avi::idx1::Idx1Body;
use crate::avi::riff::{
    self, AviHeader, Clock, IDX1_ENTRY, Idx1Entry, MAX_STREAMS, MoviLocation, StreamKind,
};

/// Chunks a keyframe restart may walk back over, about 30 s of film with one audio stream.
pub const RING: usize = 1024;

/// Stream clocks the entries keep at their keyframes, as many again at their restarts. More
/// keyframes than this holds over the stream count thin the index to every other one.
pub const CLOCK_WORDS: usize = 1 << 21;

const NONE: u8 = u8::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Track {
    /// The `NN` its chunks are named by.
    pub number: usize,
    /// `dwSampleSize`, zero for a chunk a tick.
    pub sample_size: u32,
    /// Its `dwScale/dwRate`, untimed for unknown timing.
    pub clock: Clock,
    /// `dwStart`, the ticks ahead of its first chunk.
    pub start: u64,
    /// The restart covers this stream's chunk at the keyframe.
    pub audio: bool,
    /// Nanoseconds the decoder needs ahead of a target, its pre-roll.
    pub lead_ns: u64,
}

/// The ticks a chunk of `size` bytes advances a stream's clock by. An empty chunk of a stream
/// without a sample size is a dropped frame, one tick as VfW and ffmpeg count it, for audio
/// (`frames` false) none, as ffmpeg counts its blocks.
pub fn ticks(sample_size: u32, frames: bool, size: usize) -> u64 {
    match (sample_size, size) {
        (0, 0) => u64::from(frames),
        (0, _) => 1,
        (_, 0) => 0,
        (n, s) => (s as u64 / n as u64).max(1),
    }
}

#[derive(Clone, Copy)]
struct Step {
    place: u8,
    byte: u64,
    ticks: u64,
}

/// The `idx1` read so far, into index entries and the clocks at each restart.
pub struct Scan {
    tracks: Vec<Track>,
    slot: [u8; MAX_STREAMS],
    video: Option<usize>,
    /// The clock of the video at the end its header states, none for an OpenDML file, whose first
    /// RIFF may state its own part.
    video_end: Option<u64>,
    movi_base: u64,
    /// Where the chunks `idx1` names may end, see [`riff::movi_bound`].
    end: u64,
    first_chunk: Option<u64>,
    relative: Option<bool>,
    clocks: Vec<u64>,
    /// Every stream's clock at `anchor`, or where a walk got to.
    back: Vec<u64>,
    ring: VecDeque<Step>,
    /// Each stream's ticks over the steps in the ring.
    ring_ticks: Vec<u64>,
    /// The count of steps the ring dropped from its front.
    front: u64,
    /// The step the last restart found lies before, it covers any later keyframe too.
    anchor: Option<u64>,
    last: u64,
    /// Keyframes past the time check, every `stride`th of them is indexed.
    keys: u64,
    stride: u64,
    /// The entries the clocks budget holds, the index thins at this many.
    cap: usize,
    pub entries: Vec<IndexEntry>,
    marks: Vec<u64>,
    mark_clocks: Vec<u64>,
    /// Every stream's clock at each entry's keyframe byte.
    key_clocks: Vec<u64>,
    /// Keyframes whose audio lay further ahead than the ring, restarted at their byte.
    pub cut: u32,
    pub read: u64,
    /// Stream clocks held against a keyframe's time, the walk's work.
    checks: u64,
}

impl Scan {
    // Cold path, once per element at preroll.
    #[allow(clippy::disallowed_methods)]
    pub fn new(
        tracks: Vec<Track>,
        video: usize,
        movi: &MoviLocation,
        first_chunk: Option<u64>,
        file_len: Option<u64>,
    ) -> Scan {
        let mut slot = [NONE; MAX_STREAMS];
        for (place, t) in tracks.iter().enumerate().take(NONE as usize) {
            if let Some(s) = slot.get_mut(t.number) {
                *s = place as u8;
            }
        }
        let n = tracks.len();
        Scan {
            video: (video < n && tracks[video].clock.timed()).then_some(video),
            video_end: None,
            clocks: tracks.iter().map(|t| t.start).collect(),
            tracks,
            slot,
            movi_base: movi.movi_data_start.saturating_sub(4),
            end: riff::movi_bound(movi, file_len),
            first_chunk,
            relative: None,
            back: vec![0; n],
            ring: VecDeque::new(),
            ring_ticks: vec![0; n],
            front: 0,
            anchor: None,
            last: 0,
            keys: 0,
            stride: 1,
            cap: (CLOCK_WORDS / n.max(1)).max(2),
            entries: Vec::new(),
            marks: Vec::new(),
            mark_clocks: Vec::new(),
            key_clocks: Vec::new(),
            cut: 0,
            read: 0,
            checks: 0,
        }
    }

    pub fn push(&mut self, body: &[u8]) {
        if self.ring.capacity() < RING {
            self.ring.reserve_exact(RING);
        }
        for b in body.as_chunks::<IDX1_ENTRY>().0 {
            self.entry(riff::idx1_entry(b));
        }
    }

    /// Whether the entries read hold every picture the header states, so what follows the first
    /// RIFF is a tag or padding and no more of the film.
    pub fn holds_every_picture(&self) -> bool {
        let read = self.video.map(|video| self.clocks[video]);
        self.video_end.zip(read).is_some_and(|(end, read)| read >= end)
    }

    /// The OpenDML standard index chunks `ix`, each whole from its header, one after another.
    /// Their chunks go in by file offset, each stream's index lies apart. False when one is no
    /// standard index.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn push_ix(&mut self, mut ix: &[u8]) -> bool {
        let mut all: Vec<(u64, u8, u32, bool)> = Vec::new();
        while let Some(head) = ix.get(..8) {
            let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            let (chunk, rest) = ix.split_at(ix.len().min(8usize.saturating_add(size)));
            let Some((stream, entries)) = riff::ix_entries(chunk) else { return false };
            if let Some(&place) = self.slot.get(stream).filter(|p| **p != NONE) {
                all.extend(entries.map(|e| (e.byte, place, e.size, e.key)));
            }
            ix = rest;
        }
        all.sort_by_key(|e| e.0);
        if self.ring.capacity() < RING {
            self.ring.reserve_exact(RING);
        }
        for (byte, place, size, key) in all {
            self.read += 1;
            self.chunk(usize::from(place), byte, size, key);
        }
        true
    }

    /// Every stream's clock at `byte`, where an entry restarts there or has its keyframe.
    pub fn clocks_at(&self, byte: u64) -> Option<&[u64]> {
        let w = self.tracks.len();
        let n = self.marks.partition_point(|m| *m < byte);
        if self.marks.get(n) == Some(&byte) {
            return self.mark_clocks.get(n * w..(n + 1) * w);
        }
        let k = self.entries.binary_search_by_key(&byte, |e| e.byte).ok()?;
        self.key_clocks.get(k * w..(k + 1) * w)
    }

    /// The places of the chunk head of `first`, the first `idx1` entry, read movi-relative and
    /// read absolute, when only the heads there tell which offsets `idx1` holds. Settled by them,
    /// or by where the walk finds `movi`'s first chunk, before the entries are pushed.
    pub fn places(&self, first: &Idx1Entry) -> Option<[u64; 2]> {
        let places = riff::base_places(first.offset, self.movi_base, self.first_chunk, self.end);
        places.filter(|_| self.relative.is_none())
    }

    /// Whether `idx1` offsets are movi-relative, once and before the first entry.
    pub fn settle(&mut self, relative: bool) {
        self.relative.get_or_insert(relative);
    }

    /// The base settled by where `movi`'s first chunk lies, absolute where that tells nothing.
    pub fn settle_by(&mut self, first: &Idx1Entry, first_chunk: Option<u64>) {
        let judged = riff::anchored(first.offset, self.movi_base, first_chunk, self.end);
        self.settle(judged.unwrap_or(false));
    }

    fn entry(&mut self, e: Idx1Entry) {
        self.read += 1;
        let relative = match self.relative {
            Some(relative) => relative,
            None => {
                // unread heads leave it absolute, see riff::offsets_relative
                let judged = riff::anchored(e.offset, self.movi_base, self.first_chunk, self.end);
                *self.relative.insert(judged.unwrap_or(false))
            }
        };
        let Some(place) = e
            .stream_index()
            .and_then(|n| self.slot.get(n))
            .filter(|p| **p != NONE)
            .map(|p| *p as usize)
        else {
            return;
        };
        let byte = match relative {
            true => self.movi_base.saturating_add(e.offset as u64),
            false => e.offset as u64,
        };
        if !riff::in_movi(byte, self.movi_base, self.end) {
            return;
        }
        self.chunk(place, byte, e.size, e.keyframe);
    }

    /// The chunk of the track at `place` whose header is at `byte`.
    fn chunk(&mut self, place: usize, byte: u64, size: u32, keyframe: bool) {
        if byte < self.last {
            self.front += self.ring.len() as u64;
            self.ring.clear();
            self.ring_ticks.fill(0);
            self.anchor = None;
        }
        self.last = byte;
        if keyframe && Some(place) == self.video {
            self.key(place, byte);
        }
        let t = &self.tracks[place];
        let inc = ticks(t.sample_size, !t.audio, size as usize);
        self.clocks[place] = self.clocks[place].saturating_add(inc);
        if self.ring.len() == RING
            && let Some(old) = self.ring.pop_front()
        {
            self.front += 1;
            let evicted = old.place as usize;
            self.ring_ticks[evicted] = self.ring_ticks[evicted].saturating_sub(old.ticks);
        }
        self.ring.push_back(Step { place: place as u8, byte, ticks: inc });
        self.ring_ticks[place] = self.ring_ticks[place].saturating_add(inc);
    }

    fn key(&mut self, video: usize, byte: u64) {
        let time = self.tracks[video].clock.ns(self.clocks[video]);
        if self.entries.last().is_some_and(|e| e.time_ns >= time) {
            return;
        }
        let seen = self.keys;
        self.keys += 1;
        if !seen.is_multiple_of(self.stride) {
            return;
        }
        let (at, back) = match self.walk(time) {
            Some(step) => {
                let at =
                    step.checked_sub(self.front).and_then(|offset| self.ring.get(offset as usize));
                (at.map_or(byte, |found| found.byte), &self.back)
            }
            None => {
                self.cut += 1;
                (byte, &self.clocks)
            }
        };
        let restart_ns = self
            .tracks
            .iter()
            .zip(back)
            .filter(|(t, _)| t.audio && t.clock.timed())
            .map(|(t, c)| t.clock.ns(*c))
            .fold(time, u64::min);
        self.entries.push(IndexEntry {
            time_ns: time,
            byte,
            restart: at,
            restart_ns: if at < byte { restart_ns } else { time },
        });
        self.key_clocks.extend_from_slice(&self.clocks);
        if self.marks.last().is_none_or(|m| *m < at) {
            self.marks.push(at);
            self.mark_clocks.extend_from_slice(back);
        }
        if self.entries.len() >= self.cap {
            self.thin();
        }
    }

    /// The step the latest restart covering every audio stream by `time` lies before, the
    /// ring's end for the keyframe itself, `back` then holds the clocks there. None when not
    /// even the ring's front covers. Covering only grows going back and with time, so the walk
    /// goes forward from the last restart found, each step once.
    fn walk(&mut self, time: u64) -> Option<u64> {
        let mut at = match self.anchor.filter(|step| *step >= self.front) {
            Some(anchor) => anchor,
            None => {
                let ahead = self.clocks.iter().zip(&self.ring_ticks);
                for (back, (clock, ring)) in self.back.iter_mut().zip(ahead) {
                    *back = clock.saturating_sub(*ring);
                }
                self.front
            }
        };
        if !(0..self.tracks.len()).all(|place| self.fits(place, time)) {
            return None;
        }
        while let Some(step) =
            at.checked_sub(self.front).and_then(|offset| self.ring.get(offset as usize))
        {
            let (place, before) = (step.place as usize, self.back[step.place as usize]);
            self.back[place] = before.saturating_add(step.ticks);
            if !self.fits(place, time) {
                self.back[place] = before;
                break;
            }
            at += 1;
        }
        self.anchor = Some(at);
        Some(at)
    }

    /// The stream at `place` is no audio, or its clock in `back` is due by `time`.
    fn fits(&mut self, place: usize, time: u64) -> bool {
        let track = &self.tracks[place];
        if !(track.audio && track.clock.timed()) {
            return true;
        }
        self.checks += 1;
        track.clock.ns(self.back[place]) <= time.saturating_sub(track.lead_ns)
    }

    /// Drops every other entry with the marks only they restarted at, and takes every other
    /// keyframe from here on.
    fn thin(&mut self) {
        let width = self.tracks.len();
        let (mut kept, mut kept_marks, mut old_mark) = (0, 0, 0);
        for old in (0..self.entries.len()).step_by(2) {
            let entry = self.entries[old];
            self.entries[kept] = entry;
            self.key_clocks.copy_within(old * width..(old + 1) * width, kept * width);
            kept += 1;
            if kept_marks > 0 && self.marks[kept_marks - 1] >= entry.restart {
                continue;
            }
            while self.marks.get(old_mark).is_some_and(|mark| *mark < entry.restart) {
                old_mark += 1;
            }
            if self.marks.get(old_mark) == Some(&entry.restart) {
                self.marks[kept_marks] = entry.restart;
                let from = old_mark * width..(old_mark + 1) * width;
                self.mark_clocks.copy_within(from, kept_marks * width);
                (kept_marks, old_mark) = (kept_marks + 1, old_mark + 1);
            }
        }
        self.entries.truncate(kept);
        self.key_clocks.truncate(kept * width);
        self.marks.truncate(kept_marks);
        self.mark_clocks.truncate(kept_marks * width);
        self.stride = self.stride.saturating_mul(2);
    }
}

/// The [`Scan`] of a file whose header is `header`, None without a timed video stream.
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
pub(crate) fn scan_for(
    header: &AviHeader,
    movi: &MoviLocation,
    prefix: &[u8],
    len: Option<u64>,
) -> Option<Scan> {
    let tracks: Vec<Track> = header
        .streams
        .iter()
        .map(|s| {
            let audio = s.kind == StreamKind::Audio;
            let rate = u64::from(s.samples_per_sec);
            let lead_ns = if audio {
                profluens_audio::lead_of(codec::family_for(s), rate, 0, None).pre_roll
            } else {
                0
            };
            Track {
                number: s.index,
                sample_size: s.sample_size,
                clock: s.clock().unwrap_or_default(),
                start: u64::from(s.start),
                audio,
                lead_ns,
            }
        })
        .collect();
    let video = header
        .streams
        .iter()
        .zip(&tracks)
        .position(|(s, t)| s.kind == StreamKind::Video && t.clock.timed())?;
    let first = riff::first_chunk(prefix, movi.movi_data_start);
    let mut scan = Scan::new(tracks, video, movi, first, len);
    let stated = &header.streams[video];
    scan.video_end = (stated.length > 0 && stated.super_index.is_empty())
        .then(|| u64::from(stated.start) + u64::from(stated.length));
    Some(scan)
}

/// The `idx1` entries of a file, read once and handed to each [`crate::avi::AviDemux`] over it
/// through [`crate::avi::AviDemux::with_index`].
pub struct AviIndex {
    pub scan: Scan,
    /// Every entry the `idx1` declares was read.
    pub whole: bool,
}

impl AviIndex {
    /// The index of a file of `len` bytes from its `header` through `movi` and the index
    /// [`crate::avi::Idx1At`] read, an empty one for a file without. The OpenDML standard indexes
    /// when it read them, else `idx1`, which covers the first RIFF only, the index is then not
    /// whole when more of the film follows. None for a header that does not parse or has no timed
    /// video, a demuxer reads no `idx1` for it.
    pub fn build(header: &[u8], idx1: Option<&Idx1Body>, len: Option<u64>) -> Option<AviIndex> {
        let (avi, movi) = riff::probe_header(header).ok()?;
        let movi = movi?;
        if let Some(i) = idx1.filter(|i| !i.ix.is_empty()) {
            let mut odml = scan_for(&avi, &movi, header, len)?;
            if odml.push_ix(&i.ix) && !odml.entries.is_empty() {
                return Some(AviIndex { scan: odml, whole: i.whole });
            }
        }
        let mut scan = scan_for(&avi, &movi, header, len)?;
        if let Some(relative) = idx1.and_then(|i| i.relative) {
            scan.settle(relative);
        }
        scan.push(idx1.map_or(&[][..], |i| &i.body));
        let whole = idx1.is_some_and(|i| i.whole)
            && (scan.holds_every_picture() || !riff::segmented(header, &movi, len));
        Some(AviIndex { scan, whole })
    }
}

/// The bitrate the demuxer tells at stream time `at`.
pub fn rate_at(index: &Index, measured: &ByteRate, at: Timestamp) -> Option<Bitrate> {
    match index.entries.is_empty() {
        false => rate::of_index(index, at),
        true => measured.rate().or_else(|| rate::average(index)),
    }
}

#[cfg(test)]
mod tests;
