//! The cued read of a sparse selection. When Cues place every block (`CueRelativePosition`,
//! RFC 9559 section 5.1.5.1.2.3) the blocks are read where they lie and nothing else is.
//! A block whose stamp or track is not the cue's is dropped. One dropped before any has read
//! says the Cues are untrusted, and the element walks.

use std::collections::VecDeque;

use profluens_core::memory::Memory;

use crate::mkv::cues::Cues;
use crate::mkv::ebml::{self, id};
use crate::mkv::index::SETS_BEFORE;
use crate::mkv::reader::{cluster_timestamp, cued_block};

pub(crate) const HEAD: u32 = 64;
pub(crate) const BLOCK_FIRST: u32 = 4 << 10;
pub(crate) const BLOCK_MAX: u64 = 1 << 20;
pub(crate) const IN_FLIGHT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ref {
    pub(crate) track: u64,
    pub(crate) time_ns: u64,
    pub(crate) cluster: u64,
    pub(crate) relative: u64,
    pub(crate) duration_ns: Option<u64>,
}

/// Where a block is in the order the cued ones go out in, its time, Cluster and position there.
pub(crate) type Place = (u64, u64, u64);

impl Ref {
    fn place(&self) -> Place {
        (self.time_ns, self.cluster, self.relative)
    }
}

/// `refs` ascending by time then by where the blocks lie, those alike in the order given. A
/// relative position and a count of cues each fit `u32`, see [`Cues`].
// Cold path, once per cued read.
#[allow(clippy::disallowed_methods)]
pub(crate) fn in_order(refs: &[Ref]) -> Vec<Ref> {
    let key = |(r, n): (&Ref, u64)| (r.time_ns, r.cluster, r.relative << 32 | n);
    let mut order: Vec<(u64, u64, u64)> = refs.iter().zip(0..).map(key).collect();
    order.sort_unstable();
    order.iter().map(|&(_, _, key)| refs[key as u32 as usize]).collect()
}

/// Leaves a block cued at several times its earliest cue, `refs` ascending by time.
// Cold path, once per cued read.
#[allow(clippy::disallowed_methods)]
fn cued_once(refs: &mut Vec<Ref>) {
    let place = |r: &Ref| (r.cluster, r.relative);
    let mut places: Vec<(u64, u64)> = refs.iter().map(place).collect();
    places.sort_unstable();
    if places.windows(2).all(|pair| pair[0] != pair[1]) {
        return;
    }
    let mut seen = vec![false; places.len()];
    refs.retain(|r| {
        let first = places.partition_point(|&other| other < place(r));
        !std::mem::replace(&mut seen[first], true)
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Head {
    Unknown,
    Asked(u64),
    Known { data: u64, size: Option<u64>, tick: Option<i64> },
    Bad,
}

enum Slot {
    Need(u32),
    Asked {
        tag: u64,
        len: u32,
    },
    Ready {
        mem: Memory,
        additions: Option<Memory>,
        pts_ns: u64,
        duration_ns: Option<u64>,
    },
    Dropped,
    Refused,
    /// Its track had it from the read before.
    Had,
}

#[derive(Clone, Copy)]
enum Proposal {
    Head(usize),
    Block(usize),
}

pub(crate) struct CuedFrame {
    pub(crate) track: u64,
    pub(crate) pts_ns: u64,
    pub(crate) duration_ns: Option<u64>,
    pub(crate) mem: Option<Memory>,
    /// The body of its BlockAdditions, in the slot of `mem`.
    pub(crate) additions: Option<Memory>,
}

pub(crate) struct Cued {
    refs: Vec<Ref>,
    heads: Vec<(u64, Head)>,
    first: usize,
    slots: VecDeque<Slot>,
    next: usize,
    proposal: Option<Proposal>,
    /// The tracks whose captions show beside each other.
    texts: Vec<u64>,
    /// The tracks whose captions build on the ones before.
    builds: Vec<Builds>,
    scale: u64,
    pub(crate) dropped: u32,
    read: u64,
    untrusted: bool,
    /// The head reads in flight, `(tag, index into heads)`, at most one per slot. `heads` is
    /// one per cued Cluster, a scan of it per served buffer is quadratic on a hostile Cues.
    asked_heads: Vec<(u64, usize)>,
    /// The tracks the read before this one went on with, each with the place it got to.
    had: Vec<(u64, Place)>,
}

/// A track whose captions build on the ones before, with the sets a restart counted back so far and
/// the time of the last. The blocks of a set share its time.
struct Builds {
    track: u64,
    sets: usize,
    at: Option<u64>,
}

/// The captions stamped below zero. A CueTime is unsigned (RFC 9559 section 5.1.5.1.1), so no
/// Cues names one, they are walked for from the first Cluster on.
#[derive(Default)]
pub(crate) enum Below {
    #[default]
    Unread,
    /// `seen` once a block of any track lay below zero.
    Reading {
        found: Vec<Ref>,
        seen: bool,
    },
    Read(Vec<Ref>),
}

/// The most of them kept, a file that holds more is damaged.
const BELOW_MAX: usize = 4096;

/// A block walked past looking for those below zero.
pub(crate) struct Passed {
    pub(crate) place: Ref,
    /// Stamped below zero.
    pub(crate) early: bool,
    pub(crate) caption: bool,
    pub(crate) video: bool,
}

impl Below {
    pub(crate) fn reading(&self) -> bool {
        matches!(self, Below::Reading { .. })
    }

    pub(crate) fn found(&self) -> &[Ref] {
        match self {
            Below::Read(found) => found,
            Below::Unread | Below::Reading { .. } => &[],
        }
    }

    /// Takes `block` when it is a caption below zero. False once none can follow, at the first
    /// block of a file that has none, else past what pictures are stored ahead of their time.
    pub(crate) fn passed(&mut self, block: Passed) -> bool {
        let Below::Reading { found, seen } = self else { return false };
        *seen |= block.early;
        if block.early && block.caption {
            found.push(block.place);
        }
        let ahead = block.video && block.place.time_ns < crate::mkv::index::REORDER;
        *seen && (block.early || ahead) && found.len() < BELOW_MAX
    }

    pub(crate) fn end(&mut self) {
        if let Below::Reading { found, .. } = self {
            *self = Below::Read(std::mem::take(found));
        }
    }

    /// A read cut short starts over.
    pub(crate) fn leave(&mut self) {
        if self.reading() {
            *self = Below::Unread;
        }
    }
}

impl Cued {
    /// The cued blocks of `tracks` and theirs of `below`, None where one is not placed.
    // Cold path, once per cued read.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn refs(cues: &Cues, tracks: &[u64], below: &[Ref]) -> Option<Vec<Ref>> {
        let mut refs: Vec<Ref> =
            below.iter().filter(|r| tracks.contains(&r.track)).copied().collect();
        for &track in tracks {
            let v = cues.track(track).filter(|v| v.placed())?;
            refs.extend((0..v.len()).map(|i| Ref {
                track,
                time_ns: v.times()[i],
                cluster: v.clusters()[i],
                relative: v.relative(i).unwrap_or(0),
                duration_ns: v.duration_ns(i),
            }));
        }
        let mut refs = in_order(&refs);
        cued_once(&mut refs);
        Some(refs)
    }

    /// Reads `refs` from the blocks up at `from_ns` on, `texts` the tracks whose captions show
    /// beside each other, `builds` those whose captions build on the ones before.
    // Cold path, once per cued read.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new(
        refs: Vec<Ref>,
        [texts, builds]: [&[u64]; 2],
        scale: u64,
        from_ns: u64,
    ) -> Cued {
        let mut clusters: Vec<u64> = refs.iter().map(|r| r.cluster).collect();
        clusters.sort_unstable();
        clusters.dedup();
        let heads = clusters.into_iter().map(|cluster| (cluster, Head::Unknown)).collect();
        let mut c = Cued {
            refs,
            heads,
            first: 0,
            slots: VecDeque::with_capacity(IN_FLIGHT),
            next: 0,
            proposal: None,
            texts: texts.to_vec(),
            builds: builds.iter().map(|&track| Builds { track, sets: 0, at: None }).collect(),
            scale: scale.max(1),
            dropped: 0,
            read: 0,
            untrusted: false,
            asked_heads: Vec::with_capacity(IN_FLIGHT),
            had: Vec::new(),
        };
        c.restart(from_ns);
        c
    }

    /// Leaves out what the tracks of `had` got from the read before, up to a restart.
    pub(crate) fn past(mut self, had: Vec<(u64, Place)>) -> Cued {
        self.had = had;
        self.skip();
        self
    }

    /// Where the read got to for each of `tracks`.
    // Cold path, once per link change.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn got_to(&self, tracks: impl Iterator<Item = u64>) -> Vec<(u64, Place)> {
        let next = self.refs.get(self.first).map_or((u64::MAX, 0, 0), Ref::place);
        let had = |track| self.had.iter().find(|had| had.0 == track).map_or(next, |had| had.1);
        tracks.map(|track| (track, next.max(had(track)))).collect()
    }

    fn is_had(&self, at: usize) -> bool {
        let block = &self.refs[at];
        self.had.iter().any(|&(track, to)| track == block.track && block.place() < to)
    }

    /// Moves on to the next block to read.
    fn skip(&mut self) {
        while let Some(Slot::Had) = self.slots.front() {
            self.slots.pop_front();
            self.first += 1;
        }
        while self.slots.is_empty() && self.next < self.refs.len() && self.is_had(self.next) {
            self.next += 1;
            self.first = self.next;
        }
    }

    /// Reads on from the blocks up at `from_ns`. One without a duration, a bitmap composition,
    /// is up until its track's next, so each track's last one before `from_ns` is read too,
    /// within the caption reach. Of a text every one there is, any may outlast the next. Of a
    /// track that builds on them those of the last [`SETS_BEFORE`] times, up or not.
    pub(crate) fn restart(&mut self, from_ns: u64) {
        self.slots.clear();
        self.had.clear();
        self.proposal = None;
        for (_, h) in self.asked_heads.drain(..) {
            self.heads[h].1 = Head::Unknown;
        }
        let up = |r: &Ref| {
            r.time_ns >= from_ns
                || r.duration_ns.is_some_and(|d| r.time_ns.saturating_add(d) > from_ns)
        };
        let mut next = self.refs.iter().position(up).unwrap_or(self.refs.len());
        let reach = from_ns.saturating_sub(crate::mkv::index::CAPTION_REACH);
        let ahead = next;
        self.builds.iter_mut().for_each(|of| (of.sets, of.at) = (0, None));
        for i in (0..self.refs.partition_point(|r| r.time_ns <= from_ns)).rev() {
            let r = self.refs[i];
            if r.time_ns < reach {
                break;
            }
            let last = || !self.refs[i + 1..ahead].iter().any(|o| o.track == r.track);
            let read = match self.builds.iter_mut().find(|of| of.track == r.track) {
                Some(of) => {
                    of.sets += usize::from(of.at.replace(r.time_ns) != Some(r.time_ns));
                    of.sets <= SETS_BEFORE
                }
                None => {
                    i < ahead
                        && r.duration_ns.is_none()
                        && (self.texts.contains(&r.track) || last())
                }
            };
            if read {
                next = next.min(i);
            }
        }
        self.next = next;
        self.first = next;
    }

    pub(crate) fn untrusted(&self) -> bool {
        self.untrusted
    }

    pub(crate) fn held(&self) -> usize {
        let blocks = self
            .slots
            .iter()
            .filter(|s| matches!(s, Slot::Asked { .. } | Slot::Ready { .. }))
            .count();
        self.asked_heads.len() + blocks
    }

    pub(crate) fn done(&self) -> bool {
        self.next >= self.refs.len() && self.slots.is_empty()
    }

    /// The Cluster furthest into the file.
    pub(crate) fn last_cluster(&self) -> u64 {
        self.heads.last().map_or(0, |head| head.0)
    }

    pub(crate) fn resume_byte(&self) -> Option<u64> {
        self.refs.get(self.first).map(|r| r.cluster)
    }

    pub(crate) fn resume_time(&self) -> Option<u64> {
        self.refs.get(self.first).map(|r| r.time_ns)
    }

    fn head(&self, cluster: u64) -> usize {
        self.heads.partition_point(|h| h.0 < cluster)
    }

    pub(crate) fn want(&mut self) -> Option<(u64, u32)> {
        while self.slots.len() < IN_FLIGHT && self.next < self.refs.len() {
            let had = self.is_had(self.next);
            self.slots.push_back(if had { Slot::Had } else { Slot::Need(BLOCK_FIRST) });
            self.next += 1;
        }
        for i in 0..self.slots.len() {
            let Slot::Need(len) = self.slots[i] else {
                continue;
            };
            let r = self.refs[self.first + i];
            let h = self.head(r.cluster);
            match self.heads[h].1 {
                Head::Known { data, .. } => {
                    self.proposal = Some(Proposal::Block(i));
                    return Some((data.saturating_add(r.relative), len));
                }
                Head::Unknown => {
                    self.proposal = Some(Proposal::Head(h));
                    return Some((r.cluster, HEAD));
                }
                Head::Bad => self.slots[i] = Slot::Dropped,
                Head::Asked(_) => {}
            }
        }
        None
    }

    pub(crate) fn asked(&mut self, tag: u64) {
        match self.proposal.take() {
            Some(Proposal::Head(h)) => {
                self.heads[h].1 = Head::Asked(tag);
                self.asked_heads.push((tag, h));
            }
            Some(Proposal::Block(i)) => {
                if let Some(Slot::Need(len)) = self.slots.get(i) {
                    let len = *len;
                    self.slots[i] = Slot::Asked { tag, len };
                }
            }
            None => {}
        }
    }

    pub(crate) fn unasked(&mut self) {
        self.proposal = None;
    }

    /// No buffer holds what was proposed. A block is dropped with the Cues still trusted, a head
    /// leaves its blocks unread.
    pub(crate) fn refused(&mut self) {
        match self.proposal.take() {
            Some(Proposal::Block(i)) => {
                if let Some(slot) = self.slots.get_mut(i) {
                    *slot = Slot::Refused;
                }
            }
            Some(Proposal::Head(h)) => self.heads[h].1 = Head::Bad,
            None => {}
        }
    }

    pub(crate) fn owns(&self, tag: u64) -> bool {
        self.asked_heads.iter().any(|a| a.0 == tag)
            || self.slots.iter().any(|s| matches!(s, Slot::Asked { tag: t, .. } if *t == tag))
    }

    pub(crate) fn served(&mut self, tag: u64, mem: Memory) {
        if let Some(i) = self.asked_heads.iter().position(|a| a.0 == tag) {
            let (_, h) = self.asked_heads.swap_remove(i);
            self.heads[h].1 = head_of(self.heads[h].0, mem.data());
            return;
        }
        let Some(i) =
            self.slots.iter().position(|s| matches!(s, Slot::Asked { tag: t, .. } if *t == tag))
        else {
            return;
        };
        let Slot::Asked { len, .. } = self.slots[i] else {
            return;
        };
        let r = self.refs[self.first + i];
        let (tick, size) = match self.heads[self.head(r.cluster)].1 {
            Head::Known { tick, size, .. } => (tick, size),
            _ => (None, None),
        };
        // one past the end of its Cluster is another's, whose time is not known here
        self.slots[i] = match size.is_some_and(|size| r.relative >= size) {
            true => Slot::Dropped,
            false => self.block_of(&r, tick, len, mem),
        };
    }

    fn block_of(&self, r: &Ref, tick: Option<i64>, asked: u32, mem: Memory) -> Slot {
        let data = mem.data();
        let Ok(h) = ebml::read_element_header(data, 0) else {
            return Slot::Dropped;
        };
        let Some(total) = h.size.map(|s| s.saturating_add(h.data_start as u64)) else {
            return Slot::Dropped;
        };
        if total > data.len() as u64 {
            return match (data.len() as u64) < asked as u64 || total > BLOCK_MAX {
                true => Slot::Dropped,
                false => Slot::Need(total as u32),
            };
        }
        let Ok(b) = cued_block(&data[..total as usize], tick.unwrap_or(0), self.scale) else {
            return Slot::Dropped;
        };
        // A position that is off lands on another block, its track or stamp tells.
        let pts_ns = match tick {
            Some(_) if b.pts_ns.abs_diff(r.time_ns) > self.scale => return Slot::Dropped,
            Some(_) => b.pts_ns,
            None => r.time_ns,
        };
        if b.track != r.track {
            return Slot::Dropped;
        }
        match mem.slice(b.payload.start, b.payload.len()) {
            Some(frame) => Slot::Ready {
                mem: frame,
                additions: b.additions.and_then(|at| mem.slice(at.start, at.len())),
                pts_ns,
                duration_ns: b.duration_ns.or(r.duration_ns),
            },
            None => Slot::Dropped,
        }
    }

    pub(crate) fn pop(&mut self) -> Option<CuedFrame> {
        if !matches!(self.slots.front()?, Slot::Ready { .. } | Slot::Dropped | Slot::Refused) {
            return None;
        }
        let r = self.refs[self.first];
        self.first += 1;
        let slot = self.slots.pop_front()?;
        self.skip();
        match slot {
            Slot::Ready { mem, additions, pts_ns, duration_ns } => {
                self.read += 1;
                Some(CuedFrame { track: r.track, pts_ns, duration_ns, mem: Some(mem), additions })
            }
            slot => {
                self.untrusted |= self.read == 0 && !matches!(slot, Slot::Refused);
                self.dropped += 1;
                Some(CuedFrame {
                    track: r.track,
                    pts_ns: r.time_ns,
                    duration_ns: r.duration_ns,
                    mem: None,
                    additions: None,
                })
            }
        }
    }
}

fn head_of(at: u64, data: &[u8]) -> Head {
    match ebml::read_element_header(data, 0) {
        Ok(h) if h.id == id::CLUSTER => Head::Known {
            data: at + h.data_start as u64,
            size: h.size,
            tick: data.get(h.data_start..).and_then(cluster_timestamp),
        },
        _ => Head::Bad,
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mkv::reader::Cue;
    use profluens_core::memory::Pool;

    fn file(clusters: &[(u64, &[(i16, &str)])], pad: usize) -> (Vec<u8>, Vec<Cue>) {
        let mut out = vec![0u8; pad];
        let mut cues = Vec::new();
        for (at, blocks) in clusters {
            let mut body = Vec::new();
            ebml::write_uint(&mut body, id::TIMESTAMP, *at);
            ebml::write_binary(&mut body, &[0xEC], &[0; 300]);
            for (rel, text) in blocks.iter() {
                let relative = body.len() as u64;
                let mut block = vec![0x83];
                block.extend_from_slice(&rel.to_be_bytes());
                block.push(0);
                block.extend_from_slice(text.as_bytes());
                let mut group = Vec::new();
                ebml::write_binary(&mut group, id::BLOCK, &block);
                ebml::write_uint(&mut group, id::BLOCK_DURATION, 500);
                ebml::write_binary(&mut body, id::BLOCK_GROUP, &group);
                let time_ns = (*at as i64 + *rel as i64) as u64 * 1_000_000;
                cues.push(Cue {
                    time_ns,
                    track: 3,
                    byte: out.len() as u64,
                    duration_ns: Some(500_000_000),
                    relative: Some(relative),
                });
            }
            ebml::write_binary(&mut out, id::CLUSTER, &body);
        }
        (out, cues)
    }

    fn read(cued: &mut Cued, file: &[u8]) -> Vec<(u64, Option<String>)> {
        read_within(cued, file, u32::MAX)
    }

    /// [`read`] with no buffer for a read past `most`.
    fn read_within(cued: &mut Cued, file: &[u8], most: u32) -> Vec<(u64, Option<String>)> {
        let pool = Pool::new(1 << 16);
        let mut tag = 0;
        let mut out = Vec::new();
        while !cued.done() {
            let mut asked = Vec::new();
            while let Some((offset, len)) = cued.want() {
                if len > most {
                    cued.refused();
                    continue;
                }
                cued.asked(tag);
                asked.push((tag, offset, len));
                tag += 1;
            }
            for (asked_tag, offset, len) in asked.into_iter().rev() {
                let from = (offset as usize).min(file.len());
                let bytes = &file[from..(from + len as usize).min(file.len())];
                let mut mem = pool.acquire_exact(len as usize).expect("exact");
                mem.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
                mem.set_len(bytes.len());
                assert!(cued.owns(asked_tag));
                cued.served(asked_tag, mem);
            }
            while let Some(frame) = cued.pop() {
                let text = frame.mem.map(|view| String::from_utf8_lossy(view.data()).into_owned());
                out.push((frame.pts_ns, text));
            }
        }
        out
    }

    /// A composition without a duration is up until its track's next, so a restart between
    /// two reads the one before, one with a duration only while it lasts, nothing past the reach.
    #[test]
    fn a_restart_reads_the_block_up_on_each_track() {
        let cue = |track: u64, ms: u64, dur: Option<u64>| Cue {
            time_ns: ms * 1_000_000,
            track,
            byte: ms,
            duration_ns: dur.map(|d| d * 1_000_000),
            relative: Some(1),
        };
        let open = [cue(3, 1_000, None), cue(3, 3_000, None), cue(3, 5_000, None)];
        let refs = Cued::refs(&Cues::of(&open), &[3], &[]).expect("placed");
        let c = Cued::new(refs.clone(), [&[], &[]], 1_000_000, 4_000_000_000);
        assert_eq!(c.resume_time(), Some(3_000_000_000), "the one up at 4 s");
        let c = Cued::new(refs.clone(), [&[], &[]], 1_000_000, 5_000_000_000);
        assert_eq!(c.resume_time(), Some(3_000_000_000), "up until 5 s, the next starts there");
        let c = Cued::new(refs, [&[], &[]], 1_000_000, 40_000_000_000);
        assert_eq!(c.resume_time(), None, "past the reach");
        let timed = [cue(3, 1_000, Some(500)), cue(3, 3_000, Some(500)), cue(3, 5_000, Some(500))];
        let c = Cued::new(
            Cued::refs(&Cues::of(&timed), &[3], &[]).expect("placed"),
            [&[], &[]],
            1_000_000,
            4_000_000_000,
        );
        assert_eq!(c.resume_time(), Some(5_000_000_000), "the one from 3 s ended");
        let two =
            [cue(3, 1_000, None), cue(7, 2_000, None), cue(3, 3_000, None), cue(7, 6_000, None)];
        let c = Cued::new(
            Cued::refs(&Cues::of(&two), &[3, 7], &[]).expect("placed"),
            [&[], &[]],
            1_000_000,
            4_000_000_000,
        );
        assert_eq!(c.resume_time(), Some(2_000_000_000), "track 7's last before 4 s too");
        let refs = Cued::refs(&Cues::of(&two), &[3, 7], &[]).expect("placed");
        let from = |ns| Cued::new(refs.clone(), [&[3], &[]], 1_000_000, ns).resume_time();
        assert_eq!(from(4_000_000_000), Some(1_000_000_000), "a text may outlast its next");
        assert_eq!(from(22_000_000_000), Some(3_000_000_000), "within the reach");
    }

    /// Which sets a set builds on no Cues says, so the last eight of its track are read, over or
    /// not, beside what is up on the other tracks.
    #[test]
    fn a_restart_reads_the_sets_a_set_builds_on() {
        const S: u64 = 1_000_000_000;
        let cue = |track: u64, sec: u64, dur: Option<u64>| Cue {
            time_ns: sec * S,
            track,
            byte: sec,
            duration_ns: dur.map(|d| d * S),
            relative: Some(track),
        };
        for dur in [None, Some(0), Some(3)] {
            let sets = (0..30).map(|sec| cue(3, sec, dur));
            let mut cues: Vec<Cue> = sets.chain([cue(7, 9, None), cue(7, 22, None)]).collect();
            cues.sort_by_key(|cue| cue.time_ns);
            let refs = Cued::refs(&Cues::of(&cues), &[3, 7], &[]).expect("placed");
            let mut cued = Cued::new(refs, [&[], &[3]], 1_000_000, 0);
            let mut from = |ns| {
                cued.restart(ns);
                cued.resume_time().map(|at| at / S)
            };
            assert_eq!(from(25 * S), Some(18), "18 to 25 s");
            assert_eq!(from(26 * S - 1), Some(18), "18 to 25 s");
            assert_eq!(from(5 * S), Some(0), "no more there are");
            assert_eq!(from(20 * S), Some(9), "the one up on the other track");
            assert_eq!(from(47 * S), Some(27), "within the reach");
            assert_eq!(from(60 * S), None);
        }
    }

    /// A set of a block for each segment has a cue for each, all of one time.
    #[test]
    fn a_restart_reads_every_block_of_the_sets_a_set_builds_on() {
        const S: u64 = 1_000_000_000;
        let cue = |sec: u64, part: u64| Cue {
            time_ns: sec * S,
            track: 3,
            byte: sec,
            duration_ns: None,
            relative: Some(part),
        };
        let cues: Vec<Cue> = (0..30).flat_map(|sec| (0..5).map(move |n| cue(sec, n))).collect();
        let refs = Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed");
        let mut cued = Cued::new(refs, [&[], &[3]], 1_000_000, 0);
        for (at, from) in [(25, 18), (5, 0)] {
            cued.restart(at * S);
            let first = cued.refs[cued.next];
            assert_eq!((first.time_ns / S, first.relative), (from, 0), "from the first block");
        }
    }

    /// Each track goes on from where it got to, over two changes too, until a seek.
    #[test]
    fn a_track_that_stays_gets_nothing_it_had_up_to_a_restart() {
        const S: u64 = 1_000_000_000;
        let cue = |sec: u64, track: u64| Cue {
            time_ns: sec * S,
            track,
            byte: sec,
            duration_ns: None,
            relative: Some(track),
        };
        let cues: Vec<Cue> = (0..90).flat_map(|sec| [3, 4].map(|track| cue(sec, track))).collect();
        let refs = || Cued::refs(&Cues::of(&cues), &[3, 4], &[]).expect("placed");
        let made = |from: u64| Cued::new(refs(), [&[], &[3, 4]], 1_000_000, from * S);
        // the next blocks each track is asked for, by their second
        let next = |cued: &mut Cued| {
            _ = cued.want();
            let asked = cued.slots.iter().zip(&cued.refs[cued.first..]);
            let asked = asked.filter(|(slot, _)| matches!(slot, Slot::Need(_)));
            let of = |track| {
                asked.clone().find(|(_, of)| of.track == track).map(|(_, of)| of.time_ns / S)
            };
            [of(3), of(4)]
        };
        let mut both = made(20);
        assert_eq!(next(&mut both), [Some(13), Some(13)]);
        let had = both.got_to([3].into_iter());
        let mut joined = made(5).past(had);
        assert_eq!(next(&mut joined), [Some(13), Some(0)]);
        let mut again = made(0).past(joined.got_to([3, 4].into_iter()));
        assert_eq!(next(&mut again), [Some(13), Some(0)], "changed again before it got there");
        again.restart(8 * S);
        assert_eq!(next(&mut again), [Some(1), Some(1)], "a seek reads all again");
    }

    #[test]
    fn blocks_are_read_at_their_cues_in_order() {
        let (f, cues) = file(&[(1_000, &[(0, "a"), (700, "b")]), (5_000, &[(10, "c")])], 100);
        let refs = Cued::refs(&Cues::of(&cues), &[3], &[]).expect("all placed");
        let mut c = Cued::new(refs, [&[], &[]], 1_000_000, 0);
        let got = read(&mut c, &f);
        let ms = 1_000_000;
        let want = [(1_000 * ms, "a"), (1_700 * ms, "b"), (5_010 * ms, "c")];
        assert_eq!(got, want.map(|(t, s)| (t, Some(s.to_string()))));
        assert_eq!(c.dropped, 0);
        c.restart(1_900 * ms);
        assert_eq!(read(&mut c, &f).len(), 2);
        c.restart(2_300 * ms);
        assert_eq!(read(&mut c, &f), [(5_010 * ms, Some("c".to_string()))]);
    }

    #[test]
    fn a_position_that_is_off_drops_its_block_and_a_long_block_reads_whole() {
        let long = "x".repeat(BLOCK_FIRST as usize * 2);
        let (f, mut cues) = file(&[(0, &[(0, "a"), (100, &long), (200, "c")])], 0);
        cues[2].relative = cues[2].relative.map(|r| r + 1);
        let mut c = Cued::new(
            Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed"),
            [&[], &[]],
            1_000_000,
            0,
        );
        let got = read(&mut c, &f);
        assert_eq!(got[0].1.as_deref(), Some("a"));
        assert_eq!(got[1].1.as_ref().map(|s| s.len()), Some(long.len()), "read again whole");
        assert_eq!(got[2].1, None, "off by one octet");
        assert_eq!(c.dropped, 1);
        assert!(!c.untrusted(), "blocks read before it");
        cues[0].relative = cues[0].relative.map(|r| r + 1);
        let mut c = Cued::new(
            Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed"),
            [&[], &[]],
            1_000_000,
            0,
        );
        read(&mut c, &f);
        assert!(c.untrusted(), "the first dropped");
    }

    #[test]
    fn a_position_in_the_next_cluster_drops_its_block() {
        // both blocks lie at the start of their Cluster, only that says their times apart
        let (bytes, mut cues) = file(&[(0, &[(0, "a")]), (3_000, &[(0, "b")])], 0);
        cues[0].relative = cues[1].relative.map(|at| at + cues[1].byte);
        cues.truncate(1);
        let refs = Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed");
        let mut cued = Cued::new(refs, [&[], &[]], 1_000_000, 0);
        assert_eq!(read(&mut cued, &bytes), [(0, None)]);
        assert!(cued.untrusted());
    }

    #[test]
    fn a_block_no_buffer_holds_is_dropped_and_the_cues_stay_trusted() {
        let long = "x".repeat(BLOCK_FIRST as usize * 2);
        let (bytes, cues) = file(&[(0, &[(0, &long), (100, "b")])], 0);
        let refs = Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed");
        let mut cued = Cued::new(refs, [&[], &[]], 1_000_000, 0);
        let got = read_within(&mut cued, &bytes, BLOCK_FIRST);
        let texts: Vec<_> = got.iter().map(|frame| frame.1.as_deref()).collect();
        assert_eq!(texts, [None, Some("b")]);
        assert_eq!(cued.dropped, 1);
        assert!(!cued.untrusted(), "the first dropped for its size and not its place");
    }

    /// A block cued again at a later time is read at its earliest alone. A restart between the
    /// two would else open on the later one, whose stamp is off, and have the file walked.
    #[test]
    fn a_block_cued_at_two_times_is_read_at_the_earliest() {
        let ms = 1_000_000;
        let blocks: &[(i16, &str)] = &[(0, "a"), (1_000, "b"), (4_000, "c")];
        let (bytes, mut cues) = file(&[(0, blocks)], 0);
        let clean = Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed");
        cues.push(Cue { time_ns: 3_000 * ms, ..cues[0] });
        // a tick on, so near that the read would take it for the same block and send it twice
        cues.push(Cue { time_ns: 1_001 * ms, ..cues[1] });
        let refs = Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed");
        assert_eq!(refs, clean);
        for (from, want) in [(0, &["a", "b", "c"][..]), (2_000, &["c"][..])] {
            let mut cued = Cued::new(refs.clone(), [&[], &[]], ms, from * ms);
            let got = read(&mut cued, &bytes);
            let texts: Vec<_> = got.iter().filter_map(|frame| frame.1.as_deref()).collect();
            assert_eq!(texts, want, "from {from} ms");
            assert!(!cued.untrusted() && cued.dropped == 0, "from {from} ms");
        }
    }

    /// The order by two stable sorts [`Cued::refs`] stands for.
    #[test]
    fn refs_are_in_the_order_of_the_stable_sorts() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut below = |most: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % most
        };
        for round in 0..200u64 {
            // from nearly every block cued twice to nearly none
            let spread = 2 + round * round / 4;
            let mut cues: Vec<Cue> = (0..below(150))
                .map(|n| Cue {
                    time_ns: below(20 + round),
                    track: 3 + below(3),
                    byte: below(spread),
                    duration_ns: Some(n),
                    relative: Some(below(4)),
                })
                .collect();
            cues.extend([3, 4, 5].map(|track| Cue {
                time_ns: 7,
                track,
                byte: 1,
                duration_ns: None,
                relative: Some(2),
            }));
            let packed = Cues::of(&cues);
            let mut want: Vec<Ref> = Vec::new();
            for view in [5, 3, 4].map(|track| packed.track(track).expect("cued")) {
                want.extend(view.iter().map(|cue| Ref {
                    track: cue.track,
                    time_ns: cue.time_ns,
                    cluster: cue.byte,
                    relative: cue.relative.expect("placed"),
                    duration_ns: cue.duration_ns,
                }));
            }
            want.sort_by_key(|r| (r.cluster, r.relative, r.time_ns));
            want.dedup_by_key(|r| (r.cluster, r.relative));
            want.sort_by_key(|r| r.time_ns);
            assert_eq!(Cued::refs(&packed, &[5, 3, 4], &[]), Some(want), "round {round}");
        }
    }

    /// Each bogus Cluster costs one head read, and finding the read among the in-flight asks
    /// must not scan every cued Cluster, or a hostile Cues makes the selection quadratic.
    #[test]
    fn a_run_of_cues_at_bogus_clusters_is_dropped_one_head_read_each() {
        let (f, mut cues) = file(&[(0, &[(0, "a")])], 0);
        let n = 50_000u64;
        cues.extend((1..=n).map(|k| Cue {
            time_ns: k * 1_000_000,
            track: 3,
            byte: f.len() as u64 + k * 64,
            duration_ns: None,
            relative: Some(0),
        }));
        let mut c = Cued::new(
            Cued::refs(&Cues::of(&cues), &[3], &[]).expect("placed"),
            [&[], &[]],
            1_000_000,
            0,
        );
        let got = read(&mut c, &f);
        assert_eq!(got.len(), n as usize + 1);
        assert_eq!(got[0].1.as_deref(), Some("a"));
        assert_eq!(c.dropped, n as u32);
        assert!(!c.untrusted(), "the first block read");
        assert_eq!(c.held(), 0, "no head ask left in flight");
    }

    #[test]
    fn a_track_with_a_cue_that_does_not_place_its_block_is_walked() {
        let (_, mut cues) = file(&[(0, &[(0, "a"), (100, "b")])], 0);
        assert!(Cued::refs(&Cues::of(&cues), &[3], &[]).is_some());
        assert!(Cued::refs(&Cues::of(&cues), &[4], &[]).is_none(), "a track with no cue");
        let twice = cues[0];
        cues.push(twice);
        assert_eq!(
            Cued::refs(&Cues::of(&cues), &[3], &[]).map(|r| r.len()),
            Some(2),
            "a block cued twice once"
        );
        cues[1].relative = None;
        assert!(Cued::refs(&Cues::of(&cues), &[3], &[]).is_none());
    }
}
