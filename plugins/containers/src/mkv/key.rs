//! One key of a video track, read alone where its cue says. The place of the block
//! (`CueRelativePosition`, RFC 9559 section 5.1.5.1.2.3) is tried first. Without one, or where
//! another block lies there, the Cluster is walked block to block.

use std::fmt;

use profluens_core::fetch::{Fetch, Need, Step};

use crate::inflate::InflateError;
use crate::mkv::ebml::{self, ReadError, id};
use crate::mkv::encoding::{self, Refusal};
use crate::mkv::parsed::Parsed;
use crate::mkv::reader::{
    Track, block_pts_ns, cluster_tick, cluster_timestamp, cued_block, parse_block_header,
};

/// The largest picture read, a larger one is told of and left.
pub const KEY_MAX: usize = 4 << 20;

/// What a read of the start of a block takes, small blocks behind it come with it.
const WINDOW: usize = 4 << 10;
/// What tells a block apart, its header and in a BlockGroup the elements ahead of the Block.
const PEEK: usize = 64;
/// The reads a walk takes at most, a damaged file may hold a Cluster of any size.
const WALK_READS: u32 = 4096;

/// Why [`KeyRead`] read no key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// The track is unknown or has no cue at that time.
    NotCued,
    /// No key of the track with that time lies in the Cluster its cue names.
    Missing,
    /// The picture is larger than [`KEY_MAX`].
    TooLarge {
        len: u64,
    },
    Refused(Refusal),
    Undecoded(InflateError),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::NotCued => f.write_str("no cue of the track at that time"),
            KeyError::Missing => f.write_str("no such key in the cued Cluster"),
            KeyError::TooLarge { len } => write!(f, "a key of {len} octets, past {KEY_MAX}"),
            KeyError::Refused(why) => write!(f, "{why}"),
            KeyError::Undecoded(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for KeyError {}

/// The buffers a [`KeyRead`] reads into, kept from one key to the next.
#[derive(Debug, Default)]
pub struct KeyBuf {
    bytes: Vec<u8>,
    decoded: Vec<u8>,
    scratch: Vec<u8>,
    frame: std::ops::Range<usize>,
    coded: bool,
}

impl KeyBuf {
    /// The key read last as its Block holds it, any ContentEncoding undone. Empty before one was
    /// read and behind a read that failed.
    pub fn frame(&self) -> &[u8] {
        let from = if self.coded { &self.decoded } else { &self.bytes };
        from.get(self.frame.clone()).unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
enum State {
    Cluster,
    Block,
    /// A block of the key's track and time, so long.
    Whole(usize),
}

enum Peeked {
    Block {
        track: u64,
        rel: i16,
        delta: bool,
    },
    Time(i64),
    Other,
    /// The Block of a group lies behind what was read of it.
    Unread,
}

/// Reads one key into a [`KeyBuf`], see [`Fetch`].
pub struct KeyRead<'a> {
    buf: &'a mut KeyBuf,
    track: &'a Track,
    scale: u64,
    time_ns: u64,
    relative: Option<u64>,
    state: State,
    /// Where the buffer starts in the file, how much of it was read and is wanted.
    at: u64,
    held: usize,
    wanted: usize,
    /// The file ended inside the last read.
    ended: bool,
    /// The element looked at, an offset into the buffer.
    pos: usize,
    /// The Cluster's first child and its end in the file.
    first: u64,
    end: u64,
    tick: Option<i64>,
    /// The element looked at is the one the cue places.
    placed: bool,
    reads: u32,
}

impl<'a> KeyRead<'a> {
    /// The key of `track` that `parsed` has a cue for at `time_ns`, a time of
    /// [`TrackView::times`](crate::mkv::TrackView::times).
    pub fn new(
        parsed: &'a Parsed,
        track: u64,
        time_ns: u64,
        buf: &'a mut KeyBuf,
    ) -> Result<KeyRead<'a>, KeyError> {
        (buf.frame, buf.coded) = (0..0, false);
        let own = parsed.tracks.iter().find(|own| own.track_number == track);
        let own = own.ok_or(KeyError::NotCued)?;
        if let Some(why) = own.coding.refused {
            return Err(KeyError::Refused(why));
        }
        let cues = parsed.cues.track(track).ok_or(KeyError::NotCued)?;
        let cue = cues.times().partition_point(|&time| time < time_ns);
        if cues.times().get(cue) != Some(&time_ns) {
            return Err(KeyError::NotCued);
        }
        Ok(KeyRead {
            buf,
            track: own,
            scale: parsed.tick.max(1),
            time_ns,
            relative: cues.relative(cue),
            state: State::Cluster,
            at: cues.clusters()[cue],
            held: 0,
            wanted: WINDOW,
            ended: false,
            pos: 0,
            first: 0,
            end: parsed.segment_end.unwrap_or(u64::MAX),
            tick: None,
            placed: false,
            reads: 0,
        })
    }

    fn window(&mut self, from: u64) -> Result<(), KeyError> {
        self.reads += 1;
        if self.reads > WALK_READS {
            return Err(KeyError::Missing);
        }
        (self.at, self.held, self.wanted, self.pos) = (from, 0, WINDOW, 0);
        self.ended = false;
        Ok(())
    }

    /// Looks at the element at `from` of the file next, read again unless enough of it is held.
    fn go(&mut self, from: u64) -> Result<(), KeyError> {
        self.state = State::Block;
        let near = from.checked_sub(self.at).and_then(|ahead| usize::try_from(ahead).ok());
        match near.filter(|&pos| pos + PEEK <= self.held || (self.ended && pos <= self.held)) {
            Some(pos) => self.pos = pos,
            None => self.window(from)?,
        }
        Ok(())
    }

    /// The element looked at is not the key. A wrong place has the Cluster walked, a walk that
    /// ends has no key.
    fn astray(&mut self) -> Result<(), KeyError> {
        if !std::mem::take(&mut self.placed) {
            return Err(KeyError::Missing);
        }
        self.go(self.first)
    }

    fn cluster(&mut self) -> Result<(), KeyError> {
        let data = &self.buf.bytes[..self.held];
        let head = ebml::read_element_header(data, 0).map_err(|_| KeyError::Missing)?;
        if head.id != id::CLUSTER {
            return Err(KeyError::Missing);
        }
        self.first = self.at.saturating_add(head.data_start as u64);
        if let Some(size) = head.size {
            self.end = self.end.min(self.first.saturating_add(size));
        }
        self.tick = cluster_timestamp(&data[head.data_start..]);
        let place = self.relative.map(|relative| self.first.saturating_add(relative));
        self.placed = place.is_some_and(|place| place < self.end);
        self.go(place.filter(|_| self.placed).unwrap_or(self.first))
    }

    fn block(&mut self) -> Result<(), KeyError> {
        let from = self.at.saturating_add(self.pos as u64);
        if from >= self.end {
            return self.astray();
        }
        let data = &self.buf.bytes[self.pos..self.held];
        let Ok(head) = ebml::read_element_header(data, 0) else {
            return self.astray();
        };
        // an element of unknown size is the next Cluster, or damage
        let (Some(size), false) = (head.size, head.id == id::CLUSTER) else {
            return self.astray();
        };
        let len = size.saturating_add(head.data_start as u64);
        let (track, rel, delta) = match peek(head, data) {
            Peeked::Block { track, rel, delta } => (track, rel, delta),
            Peeked::Unread if self.pos > 0 && !self.ended => return self.window(from),
            _ if self.placed => return self.astray(),
            Peeked::Time(tick) => {
                self.tick = Some(tick);
                return self.go(from.saturating_add(len));
            }
            Peeked::Other | Peeked::Unread => return self.go(from.saturating_add(len)),
        };
        // without the time of its Cluster a placed block is told by its track alone
        let near = self.tick.map_or(self.placed, |tick| {
            block_pts_ns(tick, rel, self.scale).0.abs_diff(self.time_ns) <= self.scale
        });
        if track != self.track.track_number || delta || !near {
            return if self.placed { self.astray() } else { self.go(from.saturating_add(len)) };
        }
        let len = usize::try_from(len).ok().filter(|&len| len <= KEY_MAX + WINDOW);
        let len = len.ok_or(KeyError::TooLarge { len: size })?;
        self.buf.bytes.copy_within(self.pos..self.held, 0);
        (self.at, self.held, self.pos) = (from, self.held - self.pos, 0);
        (self.wanted, self.state) = (len, State::Whole(len));
        Ok(())
    }

    /// Whether the block is a key, its picture then in the buffer.
    fn whole(&mut self, len: usize) -> Result<bool, KeyError> {
        if self.held < len {
            self.astray()?;
            return Ok(false);
        }
        let block = cued_block(&self.buf.bytes[..len], self.tick.unwrap_or(0), self.scale);
        let Some(block) = block.ok().filter(|block| block.keyframe) else {
            if self.placed {
                self.astray()?;
            } else {
                self.go(self.at.saturating_add(len as u64))?;
            }
            return Ok(false);
        };
        let KeyBuf { bytes, decoded, scratch, frame, coded } = &mut *self.buf;
        *frame = block.payload;
        *coded = !self.track.coding.frames.is_empty();
        if *coded {
            let stored = &bytes[frame.clone()];
            encoding::decode(&self.track.coding.frames, stored, decoded, scratch, KEY_MAX)
                .map_err(KeyError::Undecoded)?;
            *frame = 0..decoded.len();
        }
        if frame.len() > KEY_MAX {
            let len = std::mem::take(frame).len() as u64;
            return Err(KeyError::TooLarge { len });
        }
        Ok(true)
    }
}

/// What the element of `head` at the start of `data` is, read from its first octets.
fn peek(head: ebml::ElementHeader<'_>, data: &[u8]) -> Peeked {
    let block = |at: usize, simple: bool| match parse_block_header(data.get(at..).unwrap_or(&[])) {
        Ok((track, rel, flags, _)) => {
            Peeked::Block { track, rel, delta: simple && flags & 0x80 == 0 }
        }
        Err(_) => Peeked::Unread,
    };
    if head.id == id::SIMPLE_BLOCK {
        return block(head.data_start, true);
    }
    if head.id == id::TIMESTAMP {
        let body = head.data_end().ok().flatten().and_then(|end| data.get(head.data_start..end));
        return body.map_or(Peeked::Unread, |body| Peeked::Time(cluster_tick(body)));
    }
    if head.id != id::BLOCK_GROUP {
        return Peeked::Other;
    }
    let mut at = head.data_start;
    loop {
        let child = match ebml::read_element_header(data, at) {
            Ok(child) => child,
            Err(ReadError::Incomplete) => return Peeked::Unread,
            Err(_) => return Peeked::Other,
        };
        if child.id == id::BLOCK {
            return block(child.data_start, false);
        }
        match child.data_end() {
            Ok(Some(end)) => at = end,
            _ => return Peeked::Other,
        }
    }
}

impl Fetch for KeyRead<'_> {
    type Out = ();
    type Err = KeyError;

    fn poll(&mut self) -> Result<Step<()>, KeyError> {
        loop {
            if self.held < self.wanted && !self.ended {
                let at = self.at.saturating_add(self.held as u64);
                return Ok(Step::Need(Need { at, len: self.wanted - self.held }));
            }
            match self.state {
                State::Cluster => self.cluster()?,
                State::Block => self.block()?,
                State::Whole(len) => {
                    if self.whole(len)? {
                        return Ok(Step::Done(()));
                    }
                }
            }
        }
    }

    fn buf(&mut self) -> &mut [u8] {
        if self.buf.bytes.len() < self.wanted {
            self.buf.bytes.resize(self.wanted, 0);
        }
        &mut self.buf.bytes[self.held..self.wanted]
    }

    fn filled(&mut self, n: usize) {
        self.ended = n < self.wanted - self.held;
        self.held += n;
    }
}
