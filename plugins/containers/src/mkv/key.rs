//! One key of a video track, read alone where its cue says. The place of the block
//! (`CueRelativePosition`, RFC 9559 section 5.1.5.1.2.3) is tried first. Without one, or where
//! another block lies there, the Cluster is walked block to block.
//!
//! The first pass over the cues of the time takes a key of that very time, or one its cue places
//! within a tick of it. A key that is only near is remembered, a second pass starts at the first of
//! those and takes what is near.

use std::fmt;

use profluens_core::fetch::{Fetch, Need, Step};

use crate::inflate::InflateError;
use crate::mkv::cues::TrackView;
use crate::mkv::ebml::{self, id};
use crate::mkv::encoding::{self, Refusal};
use crate::mkv::parsed::Parsed;
use crate::mkv::pull::past_segment;
use crate::mkv::reader::{Track, block_frames, block_pts_ns, cluster_tick, parse_block_header};

/// The largest picture read, a larger one is told of and left.
pub const KEY_MAX: usize = 4 << 20;
/// The reads one key takes at most, a damaged file may hold a Cluster of any size.
pub const WALK_READS: u32 = 4096;

/// What a read of the start of a block takes, small blocks behind it come with it.
const WINDOW: usize = 4 << 10;
/// What tells an element apart, its header and that of a Block.
const PEEK: usize = 64;
/// The reads the first pass leaves for the second one.
const SPARE: u32 = 64;
/// The octets of Blocks that turn out to be no key a pass reads, one more Block may go past it.
/// Damage could else have large ones read over and over.
const VAIN_MAX: usize = 4 * KEY_MAX;

/// Why [`KeyRead`] read no key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// The track is unknown or has no cue at that time.
    NotCued,
    /// No key of the track with that time lies in a Cluster its cues name.
    Missing,
    /// The reads allowed, or the octets that may be read in vain, were spent and no key was found.
    /// One may lie further on.
    Exhausted,
    /// The picture is larger than [`KEY_MAX`].
    TooLarge {
        /// The octets its Block stores, those of a lace all counted. None for one that grew past
        /// the limit as its ContentEncoding was undone, which stops there and leaves its size
        /// unknown.
        len: Option<u64>,
    },
    Refused(Refusal),
    Undecoded(InflateError),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::NotCued => f.write_str("no cue of the track at that time"),
            KeyError::Missing => f.write_str("no such key in the cued Cluster"),
            KeyError::Exhausted => f.write_str("out of reads before such a key was found"),
            KeyError::TooLarge { len: Some(len) } => {
                write!(f, "a key of {len} octets, past {KEY_MAX}")
            }
            KeyError::TooLarge { len: None } => write!(f, "a key that decodes past {KEY_MAX}"),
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
    lace: Vec<usize>,
    frame: std::ops::Range<usize>,
    coded: bool,
}

impl KeyBuf {
    /// The key read last as its Block holds it, any ContentEncoding undone, the first frame of a
    /// lace. Empty before one was read and behind a read that failed, and for a key that stores no
    /// octets.
    pub fn frame(&self) -> &[u8] {
        let from = if self.coded { &self.decoded } else { &self.bytes };
        from.get(self.frame.clone()).unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
enum State {
    /// The head of the Cluster a cue names.
    Cluster,
    /// The elements ahead of its first block, its Timestamp among them.
    Time,
    /// An element of the Cluster, or of the group looked in.
    Element,
    /// What lies behind a Block taken, a ReferenceBlock in its group makes it no key.
    Rest,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Time,
    Simple,
    Group,
    Block,
    Reference,
    Other,
}

/// An element that ends where it may.
#[derive(Clone, Copy)]
struct Element {
    kind: Kind,
    size: u64,
    /// Where its body starts in the buffer.
    body: usize,
    /// Where the one behind it starts in the file.
    next: u64,
}

/// A BlockGroup looked in, its place in the file.
#[derive(Clone, Copy)]
struct Group {
    from: u64,
    end: u64,
}

/// The first key near the time and its Cluster, where the second pass starts.
#[derive(Clone, Copy)]
struct Spot {
    cue: usize,
    from: u64,
    end: u64,
    tick: Option<i64>,
}

/// How the time of a block meets the cue's.
#[derive(Clone, Copy, PartialEq)]
enum Fit {
    Exact,
    /// Within a tick, muxers round the times of cues and blocks apart.
    Near,
    /// Before zero with a cue at zero, which a cue cannot lie before.
    Clamped,
    Off,
}

/// Reads one key into a [`KeyBuf`], see [`Fetch`].
pub struct KeyRead<'a> {
    buf: &'a mut KeyBuf,
    track: &'a Track,
    cues: TrackView<'a>,
    /// The cue followed, those of the same time come behind it.
    cue: usize,
    scale: u64,
    time_ns: u64,
    segment_end: Option<u64>,
    state: State,
    /// Where the buffer starts in the file, how much of it was read and is wanted. With a Block
    /// kept this places what lies behind it.
    at: u64,
    held: usize,
    wanted: usize,
    /// The file ended inside the last read.
    ended: bool,
    /// The octets of a Block taken, at the start of the buffer, and where its body starts.
    kept: usize,
    body: usize,
    /// The size of the picture of a Block taken that is too large to keep.
    large: Option<u64>,
    /// The element looked at, in the file and in the buffer.
    from: u64,
    pos: usize,
    group: Option<Group>,
    /// Where the walk of the Cluster starts and the Cluster ends in the file.
    first: u64,
    end: u64,
    tick: Option<i64>,
    /// Where the cue places its block.
    place: Option<u64>,
    /// The element looked at is the one the cue places.
    placed: bool,
    near: Option<Spot>,
    /// The second pass, a key near the time will do.
    loose: bool,
    reads: u32,
    /// The octets the pass read in vain.
    vain: usize,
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
            cues,
            cue,
            scale: parsed.tick.max(1),
            time_ns,
            segment_end: parsed.segment_end,
            state: State::Cluster,
            at: 0,
            held: 0,
            wanted: 0,
            ended: false,
            kept: 0,
            body: 0,
            large: None,
            from: cues.clusters()[cue],
            pos: 0,
            group: None,
            first: 0,
            end: u64::MAX,
            tick: None,
            place: None,
            placed: false,
            near: None,
            loose: false,
            reads: 0,
            vain: 0,
        })
    }

    /// Whether another read may be made. Else the second pass was begun or there is no key.
    fn spend(&mut self) -> Result<bool, KeyError> {
        let most = if self.loose { WALK_READS } else { WALK_READS - SPARE };
        if self.reads < most && self.vain <= VAIN_MAX {
            self.reads += 1;
            return Ok(true);
        }
        self.settle(KeyError::Exhausted)?;
        Ok(false)
    }

    /// The pass is over. The second one starts at the key remembered, without one there is none.
    fn settle(&mut self, none: KeyError) -> Result<(), KeyError> {
        let spot = self.near.filter(|_| !self.loose).ok_or(none)?;
        self.cut(self.kept);
        (self.cue, self.from, self.end, self.tick) = (spot.cue, spot.from, spot.end, spot.tick);
        (self.group, self.placed, self.loose, self.vain) = (None, false, true, 0);
        self.state = State::Element;
        Ok(())
    }

    /// Drops the first `pos` octets of the buffer.
    fn cut(&mut self, pos: usize) {
        self.buf.bytes.copy_within(pos..self.held, 0);
        self.at = self.at.saturating_add(pos as u64);
        self.held -= pos;
        (self.wanted, self.kept) = (self.held, 0);
    }

    /// Whether the buffer holds what tells the element looked at apart, which ends by `limit`.
    /// Else it is asked for behind what is kept, or the pass is over.
    fn hold(&mut self, limit: u64) -> Result<bool, KeyError> {
        let least = limit.saturating_sub(self.from).min(PEEK as u64) as usize;
        let ahead = self.from.checked_sub(self.at).and_then(|ahead| usize::try_from(ahead).ok());
        let held = ahead.filter(|&pos| {
            pos.saturating_add(least) <= self.held || (self.ended && pos <= self.held)
        });
        if let Some(pos) = held {
            debug_assert!(pos >= self.kept, "a Block kept is looked into");
            self.pos = pos;
            return Ok(true);
        }
        if self.spend()? {
            self.at = self.from.saturating_sub(self.kept as u64);
            (self.held, self.wanted) = (self.kept, self.kept + WINDOW);
            self.ended = false;
        }
        Ok(false)
    }

    /// The element looked at. None for damage, one that runs past `limit` or the next Cluster
    /// behind one of unknown size.
    fn look(&self, limit: u64) -> Option<Element> {
        let data = &self.buf.bytes[self.pos..self.held];
        let head = ebml::read_element_header(data, 0).ok()?;
        let kind = match head.id {
            id::CLUSTER => return None,
            id::TIMESTAMP => Kind::Time,
            id::SIMPLE_BLOCK => Kind::Simple,
            id::BLOCK_GROUP => Kind::Group,
            id::BLOCK => Kind::Block,
            id::REFERENCE_BLOCK => Kind::Reference,
            _ => Kind::Other,
        };
        let size = head.size?;
        let next = self.from.checked_add(head.data_start as u64)?.checked_add(size)?;
        let element = Element { kind, size, body: self.pos + head.data_start, next };
        (next <= limit).then_some(element)
    }

    /// The Cluster Timestamp `element` states, none for a body that is not held.
    fn stated(&self, element: Element) -> Option<i64> {
        let size = usize::try_from(element.size).ok()?;
        self.buf.bytes[element.body..self.held].get(..size).map(cluster_tick)
    }

    /// The element looked at is not the key and `next` lies behind it, none behind damage and at
    /// the end. A wrong place has the Cluster walked, a group is left whole, a walk that ends goes
    /// on at the next cue.
    fn leave(&mut self, next: Option<u64>) -> Result<(), KeyError> {
        let group = self.group.take();
        self.state = State::Element;
        if std::mem::take(&mut self.placed) {
            self.from = self.first;
            return Ok(());
        }
        match group.map(|group| group.end).or(next) {
            Some(next) => self.from = next,
            None => self.next_cue()?,
        }
        Ok(())
    }

    /// Follows the next cue of the same time.
    fn next_cue(&mut self) -> Result<(), KeyError> {
        if self.cues.times().get(self.cue + 1) != Some(&self.time_ns) {
            return self.settle(KeyError::Missing);
        }
        self.cue += 1;
        (self.state, self.from) = (State::Cluster, self.cues.clusters()[self.cue]);
        // read anew, so every cue takes one of the reads
        (self.at, self.held, self.wanted, self.ended) = (0, 0, 0, false);
        Ok(())
    }

    fn cluster(&mut self) -> Result<(), KeyError> {
        if !self.hold(u64::MAX)? {
            return Ok(());
        }
        let data = &self.buf.bytes[self.pos..self.held];
        let head = match ebml::read_element_header(data, 0) {
            Ok(head) if head.id == id::CLUSTER => head,
            _ => return self.next_cue(),
        };
        let first = self.from.saturating_add(head.data_start as u64);
        let end = head.size.map(|size| first.saturating_add(size));
        if past_segment(self.from, end, self.segment_end) {
            self.segment_end = None;
        }
        self.end = end.unwrap_or(u64::MAX).min(self.segment_end.unwrap_or(u64::MAX));
        self.place = self.cues.relative(self.cue).map(|relative| first.saturating_add(relative));
        (self.first, self.from, self.tick) = (first, first, None);
        self.state = State::Time;
        Ok(())
    }

    /// Looks for the Timestamp, then goes to the place. A Cluster that shows a block or damage or
    /// ends ahead of one leaves the time unknown.
    fn time(&mut self) -> Result<(), KeyError> {
        if self.from < self.end {
            if !self.hold(self.end)? {
                return Ok(());
            }
            let ahead = |element: &Element| !matches!(element.kind, Kind::Simple | Kind::Group);
            if let Some(element) = self.look(self.end).filter(ahead) {
                self.from = element.next;
                if element.kind == Kind::Time {
                    self.tick = self.stated(element);
                }
                if self.tick.is_none() {
                    return Ok(());
                }
                self.first = element.next;
            }
        }
        self.placed = self.place.is_some();
        self.from = self.place.unwrap_or(self.first);
        self.state = State::Element;
        Ok(())
    }

    fn element(&mut self) -> Result<(), KeyError> {
        let limit = self.group.map_or(self.end, |group| group.end);
        if self.from >= limit {
            return self.leave(None);
        }
        if !self.hold(limit)? {
            return Ok(());
        }
        let Some(element) = self.look(limit) else {
            return self.leave(None);
        };
        match (element.kind, self.group) {
            (Kind::Simple, None) | (Kind::Block, Some(_)) => return self.block(element),
            (Kind::Reference, Some(_)) => return self.leave(None),
            (Kind::Group, None) => {
                self.group = Some(Group { from: self.from, end: element.next });
                self.from = element.next - element.size;
            }
            (_, None) if self.placed => return self.leave(None),
            (kind, group) => {
                if kind == Kind::Time && group.is_none() {
                    self.tick = self.stated(element).or(self.tick);
                }
                self.from = element.next;
            }
        }
        Ok(())
    }

    /// How a block `rel` ticks into the Cluster meets the time. Without the time of its Cluster a
    /// placed one is told by its track alone.
    fn fit(&self, rel: i16) -> Fit {
        let Some(tick) = self.tick else {
            return if self.placed { Fit::Exact } else { Fit::Off };
        };
        let (pts_ns, before) = block_pts_ns(tick, rel, self.scale);
        match pts_ns.abs_diff(self.time_ns).saturating_add(before) {
            0 => Fit::Exact,
            off if off <= self.scale => Fit::Near,
            _ if before > 0 && self.time_ns == 0 => Fit::Clamped,
            _ => Fit::Off,
        }
    }

    /// Takes the Block of `element`, remembers it or leaves it.
    fn block(&mut self, element: Element) -> Result<(), KeyError> {
        let data = &self.buf.bytes[element.body..self.held];
        let Ok((track, rel, flags, start)) = parse_block_header(data) else {
            return self.leave(Some(element.next));
        };
        let fit = self.fit(rel);
        let delta = element.kind == Kind::Simple && flags & 0x80 == 0;
        let own = track == self.track.track_number && !delta && fit != Fit::Off;
        let Some(len) = element.size.checked_sub(start as u64).filter(|_| own) else {
            return self.leave(Some(element.next));
        };
        if fit != Fit::Exact && !self.loose && !(self.placed && fit == Fit::Near) {
            let from = self.group.map_or(self.from, |group| group.from);
            let spot = Spot { cue: self.cue, from, end: self.end, tick: self.tick };
            self.near.get_or_insert(spot);
            return self.leave(Some(element.next));
        }
        self.large = Some(len).filter(|&len| len > KEY_MAX as u64);
        if self.large.is_none() {
            // the start of what lies behind it in its group comes with it
            let behind = self.group.map_or(0, |group| group.end - element.next);
            let kept = element.body - self.pos + element.size as usize;
            let wanted = kept + behind.min(WINDOW as u64) as usize;
            if self.held - self.pos < wanted && !self.ended && !self.spend()? {
                return Ok(());
            }
            self.body = element.body - self.pos;
            self.cut(self.pos);
            (self.kept, self.wanted) = (kept, wanted);
        }
        (self.from, self.state) = (element.next, State::Rest);
        Ok(())
    }

    /// Whether the Block taken is a key, its picture then in the buffer.
    fn rest(&mut self) -> Result<bool, KeyError> {
        if self.held < self.kept {
            // the file ends inside it, so nothing lies behind
            self.kept = self.held;
            self.pass_over(None)?;
            return Ok(false);
        }
        let end = self.group.map_or(self.from, |group| group.end);
        if self.from < end {
            if !self.hold(end)? {
                return Ok(false);
            }
            match self.look(end).filter(|element| element.kind != Kind::Reference) {
                Some(element) => self.from = element.next,
                None => self.pass_over(Some(self.from))?,
            }
            return Ok(false);
        }
        if let Some(len) = self.large {
            return Err(KeyError::TooLarge { len: Some(len) });
        }
        let KeyBuf { bytes, decoded, scratch, lace, frame, coded } = &mut *self.buf;
        let data = &bytes[self.body..self.kept];
        let mut first = 0..0;
        let framed = block_frames(data, 0, self.scale, lace, &mut |_, _, nth, _, range| {
            if nth == 0 {
                first = range;
            }
        });
        if framed.is_err() {
            self.pass_over(Some(self.from))?;
            return Ok(false);
        }
        let steps = &self.track.coding.frames;
        if steps.is_empty() {
            *frame = self.body + first.start..self.body + first.end;
            return Ok(true);
        }
        encoding::decode(steps, &data[first], decoded, scratch, KEY_MAX).map_err(
            |why| match why {
                InflateError::TooLarge { .. } => KeyError::TooLarge { len: None },
                why => KeyError::Undecoded(why),
            },
        )?;
        (*frame, *coded) = (0..decoded.len(), true);
        Ok(true)
    }

    /// The Block taken is no key and `next` lies behind it, its octets were read in vain.
    fn pass_over(&mut self, next: Option<u64>) -> Result<(), KeyError> {
        self.vain += self.kept;
        self.cut(self.kept);
        self.leave(next)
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
                State::Time => self.time()?,
                State::Element => self.element()?,
                State::Rest => {
                    if self.rest()? {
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
