//! The seek index `mkvdemux` publishes, from the Cues or grown from the Clusters read past.
//! An entry restarts for its worst target, one on the keyframe.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

pub(crate) use profluens_core::pipeline::CAPTION_REACH;
use profluens_core::pipeline::{Index, IndexEntry};
use profluens_core::time::Timestamp;

use crate::mkv::codec::{family_for, is_audio_family, is_video_family, lead_of};
use crate::mkv::cued::{Ref, in_order};
use crate::mkv::cues::{Cues, TrackView};
use crate::mkv::reader::Track;
use crate::mkv::top::Heads;

/// A caption track's cue as `(track, start, end, byte)`.
pub(crate) type CaptionSpan = (u64, u64, u64, u64);

/// The longest pre-roll an audio track may go without beside linked video, its restart then the
/// video keyframe's own Cluster. AC3, E-AC3, AAC, DTS and FLAC are under it. MP3, Vorbis, Opus,
/// TrueHD and MLP are over and go back only within `PRE_ROLL_BYTES`. Audio may then start up to a
/// packet after the picture, the read saved is the whole group before (megabytes, a cold disk
/// seek). An audio only run keeps every lead.
pub(crate) const SHORT_PRE_ROLL: u64 = 25_000_000;

/// The most a long pre-roll steps back of the keyframe's Cluster beside linked video, read in
/// order ahead of the keyframe, 17 ms of a 30 MB/s disk. The step back over it was a whole group
/// for a few KB of audio. Audio then starts without pre-roll, as in ffmpeg.
pub const PRE_ROLL_BYTES: u64 = 512 << 10;

/// The most a restart steps back of the keyframe's Cluster for a caption beside linked video.
/// A caption up at a key was read from its block, up to [`CAPTION_REACH`] of the stream before
/// the picture, 160 MB of a 64 Mbit/s film. Within this the step is a few reads, 8 s of an
/// 8 Mbit/s film. A caption stored further back shows from its track's next one.
pub(crate) const CAPTION_BYTES: u64 = 8 << 20;

/// The first `linked` video track the Cues name (RFC 9559 section 22.1), else the first they
/// name, else the first audio track.
pub(crate) fn key_track(
    cues: &Cues,
    tracks: &[Track],
    linked: &dyn Fn(u64) -> bool,
) -> Option<u64> {
    let of = |is: fn(&str) -> bool| {
        let cued = |t: &&Track| cues.track(t.track_number).is_some();
        tracks.iter().filter(move |t| is(family_for(&t.codec_id))).filter(cued)
    };
    let plays = of(is_video_family).find(|t| linked(t.track_number));
    let first = || of(is_video_family).chain(of(is_audio_family)).next();
    plays.or_else(first).map(|t| t.track_number)
}

pub(crate) fn audio_lead(track: &Track, tick: u64) -> u64 {
    let lead = lead_of(track);
    lead.pre_roll.saturating_add(lead.packet).saturating_add(tick)
}

/// A track's cues as `(time, Cluster)`.
fn points<'a>(v: TrackView<'a>) -> impl Iterator<Item = (u64, u64)> + 'a {
    v.times().iter().copied().zip(v.clusters().iter().copied())
}

/// An audio track's cues, its lead and how many of the cues the keys so far have passed.
type AudioCues = (Vec<(u64, u64)>, u64, usize);

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn cue_entries(
    cues: &Cues,
    tracks: &[Track],
    linked: &dyn Fn(u64) -> bool,
    tick: u64,
) -> Vec<IndexEntry> {
    let (spans, left_out) = captions(cues, tracks);
    let key = key_track(cues, tracks, linked);
    cue_entries_of(cues, tracks, (&spans, &left_out), key, linked, (tick, u64::MAX))
}

/// [`cue_entries`] from the [`captions`] of `cues`, which the linked tracks leave as they are,
/// the [`key_track`] and where the first Cluster is, `start`.
// Cold path, once per linked set.
#[allow(clippy::disallowed_methods)]
pub(crate) fn cue_entries_of(
    cues: &Cues,
    tracks: &[Track],
    (spans, left_out): (&[CaptionSpan], &[u64]),
    key: Option<u64>,
    linked: &dyn Fn(u64) -> bool,
    (tick, start): (u64, u64),
) -> Vec<IndexEntry> {
    let of = |track: u64| -> Vec<(u64, u64)> {
        cues.track(track).map(|v| points(v).collect()).unwrap_or_default()
    };
    let mut keys: Vec<(u64, u64)> = match key {
        Some(k) => of(k),
        None => cues.iter().map(|c| (c.time_ns, c.byte)).collect(),
    };
    keys.dedup_by_key(|k| k.0);
    let on = |t: &&Track| linked(t.track_number);
    let video = tracks.iter().filter(on).any(|t| is_video_family(family_for(&t.codec_id)));
    let mut audio: Vec<AudioCues> = tracks
        .iter()
        .filter(on)
        .filter(|t| is_audio_family(family_for(&t.codec_id)))
        .filter(|t| !video || lead_of(t).pre_roll > SHORT_PRE_ROLL)
        .map(|track| (of(track.track_number), audio_lead(track, tick), 0))
        .collect();
    let mut captions: Vec<(u64, u64, u64)> = spans
        .iter()
        .filter(|c| linked(c.0))
        .map(|&(_, start, end, byte)| (start, end, byte))
        .collect();
    captions.sort_unstable();
    // A linked caption track the Cues leave out may have a caption up at any key, so every
    // entry goes back the reach for it.
    let uncued = left_out.iter().any(|&t| linked(t));
    // A caption up at a key, or starting before the next key, restarts at the key below its
    // block. A remux writes a bitmap block by its decode time, ahead of the key of the time it
    // shows at, so the one up at a target past the key may lie before the key's Cluster. The
    // keys are also held ascending by byte, and the captions are swept once as the keys go up.
    // Both were a scan per key, minutes on a Cues of a few hundred thousand points.
    // With no caption to place, as in most files, none of it is asked.
    let swept = if captions.is_empty() { &[][..] } else { &keys[..] };
    let mut by_byte: Vec<(u64, u64)> = swept.iter().map(|&(time, byte)| (byte, time)).collect();
    // a film may start with its sound and captions, ahead of the first keyframe
    let first = keys.first().filter(|key| start < key.1).map(|key| (key.0, (0, start)));
    by_byte.extend(first.filter(|_| !captions.is_empty()).map(|_| (start, 0)));
    by_byte.sort_unstable();
    let mut text: Vec<Option<(u64, u64)>> = vec![None; keys.len()];
    let mut up: BinaryHeap<Reverse<(u64, u64, u64)>> = BinaryHeap::new();
    let mut next = 0;
    for (i, &(time, byte)) in swept.iter().enumerate() {
        let until = keys.get(i + 1).map_or(u64::MAX, |key| key.0);
        while let Some(&(start, end, byte)) = captions.get(next).filter(|c| c.0 < until) {
            up.push(Reverse((byte, start, end)));
            next += 1;
        }
        let reach = time.saturating_sub(CAPTION_REACH);
        let below = |block: u64| {
            let n = by_byte.partition_point(|k| k.0 <= block);
            by_byte[..n].last().map(|&(b, t)| (t, b))
        };
        // Beside video a block whose key lies over the cap below this one is not gone back
        // for. Later keys lie further on, Cues out of byte order lose the step.
        let far = |block: u64| {
            video && below(block).is_some_and(|at| byte.saturating_sub(at.1) > CAPTION_BYTES)
        };
        // Gone, out of reach, ahead of the film or too far stays so, the keys only move forward.
        while let Some(Reverse((block, start, end))) = up.peek()
            && (*start < reach || *end <= time || below(*block).is_none() || far(*block))
        {
            up.pop();
        }
        text[i] = up.peek().and_then(|Reverse((block, _, _))| below(*block));
    }
    if uncued {
        uncued_back(&keys, video, &mut text);
        let back = |key: &(u64, u64)| !video || key.1.saturating_sub(start) <= CAPTION_BYTES;
        for (slot, key) in text.iter_mut().zip(&keys) {
            if let Some(first) = first.filter(|f| key.0.saturating_sub(CAPTION_REACH) < f.0)
                && back(key)
            {
                *slot = Some(first.1);
            }
        }
    }
    keys.iter()
        .zip(text)
        .map(|(&(time, byte), text)| {
            let mut earliest = (time, byte);
            let near = |at: &(u64, u64)| !video || byte.saturating_sub(at.1) <= PRE_ROLL_BYTES;
            for (own, lead, passed) in &mut audio {
                let list = if own.is_empty() { &keys[..] } else { &own[..] };
                // the keys ascend, so what the last one passed stays passed
                let from = time.saturating_sub(*lead);
                *passed += list[*passed..].iter().take_while(|cue| cue.0 <= from).count();
                let ahead = list[..*passed].last().copied().filter(near);
                let first = first.map(|first| first.1).filter(|_| *passed == 0).filter(near);
                if let Some(at) = ahead.or(first) {
                    earliest = earliest.min(at);
                }
            }
            if let Some(at) = text {
                earliest = earliest.min(at);
            }
            let (restart_ns, restart) = restart_of(earliest, time, byte);
            IndexEntry { time_ns: time, byte, restart, restart_ns }
        })
        .collect()
}

/// Restarts each entry of an `index` read so far where `lead` ahead of it is, by the entry or the
/// estimate there, for a sound alone whose decoder warms up on the way.
// Cold path, once per publication.
#[allow(clippy::disallowed_methods)]
pub(crate) fn warm_up(index: &mut Index, lead: u64) {
    let ahead = |entry: &IndexEntry| index.resolve(Timestamp(entry.time_ns.saturating_sub(lead)));
    let starts: Vec<Option<(u64, Timestamp)>> = index.entries.iter().map(ahead).collect();
    for (entry, start) in index.entries.iter_mut().zip(starts) {
        if let Some((byte, at)) = start.filter(|start| start.0 < entry.byte) {
            (entry.restart, entry.restart_ns) = (byte, at.0);
        }
    }
}

/// The stamp and byte a key at `time` and `byte` restarts at for the `earliest` its tracks ask.
/// Cues out of byte order may put that byte past the key's, which is then read from the key's
/// Cluster on.
fn restart_of(earliest: (u64, u64), time: u64, byte: u64) -> (u64, u64) {
    if earliest.0 < time { (earliest.0, earliest.1.min(byte)) } else { (time, byte) }
}

/// Takes into `text` what a linked caption track the Cues leave out asks of each of `keys`,
/// ascending by time. That is the first key from the last at or before the reach, else the
/// first, beside video the first whose byte is at most [`CAPTION_BYTES`] below the key's. A
/// scan per key was O(keys x keys in reach), minutes on a crafted Cues.
// Cold path, once per linked set.
#[allow(clippy::disallowed_methods)]
fn uncued_back(keys: &[(u64, u64)], video: bool, text: &mut [Option<(u64, u64)>]) {
    // The keys from `pushed` on that lie over every byte before them from there, nearest on
    // top. Each pushed and popped once, the reach only moves back as the keys are walked back.
    let mut chain: Vec<usize> = Vec::new();
    let mut pushed = keys.len();
    for (place, &(time, byte)) in keys.iter().enumerate().rev() {
        let reach = time.saturating_sub(CAPTION_REACH);
        let from = keys.partition_point(|key| key.0 <= reach).saturating_sub(1);
        while pushed > from {
            pushed -= 1;
            while chain.last().is_some_and(|&top| keys[top].1 <= keys[pushed].1) {
                uncued_step();
                chain.pop();
            }
            uncued_step();
            chain.push(pushed);
        }
        // The first key from `from` at or over the floor lies over all before it, so on the
        // chain, the nearest of those at or over it. The key itself is one.
        let least = if video { byte.saturating_sub(CAPTION_BYTES) } else { 0 };
        let over = chain.partition_point(|&link| {
            uncued_step();
            keys[link].1 >= least
        });
        if let Some(&at) = over.checked_sub(1).and_then(|below| chain.get(below))
            && let Some(slot) = text.get_mut(place)
        {
            *slot = Some(slot.map_or(keys[at], |own| own.min(keys[at])));
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The keys looked at going back for an uncued caption track, for the bound test.
    static UNCUED_STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[inline]
fn uncued_step() {
    #[cfg(test)]
    UNCUED_STEPS.with(|steps| steps.set(steps.get() + 1));
}

/// Whether the CodecID is one of captions, known or not. A sound no codec is known for is none.
pub(crate) fn is_caption(track: &Track) -> bool {
    track.codec_id.starts_with("S_") || track.codec_id.starts_with("D_WEBVTT")
}

/// Whether captions of `track` show beside each other, a text. A bitmap composition replaces
/// the one before.
pub(crate) fn overlaps(track: &Track) -> bool {
    matches!(family_for(&track.codec_id), "subtitle/srt" | "subtitle/ass" | "subtitle/vtt")
}

/// How many captions of a track that [`builds_on`] them a restart goes back, those of one time are
/// one.
pub(crate) const SETS_BEFORE: usize = 8;

/// Whether a caption of `track` may show only with the ones before it. A PGS display set of
/// composition_state 0 uses the objects of its epoch, a DVB page of page_state 0 the regions of
/// the last whole one (FFmpeg pgssubdec.c, dvbsubdec.c). The Cues do not say which are whole.
pub(crate) fn builds_on(track: &Track) -> bool {
    matches!(family_for(&track.codec_id), "subtitle/pgs" | "subtitle/dvb")
}

/// Every cue of every caption track as `(track, start, end, byte)` in cue order, and the
/// caption tracks the Cues leave out. A cue without a duration (RFC 9559 section 5.1.5.1.2.4) is
/// up until its track's next cue for a bitmap composition. A text may outlast the next, only
/// its block says, and is taken to be up for the reach.
// Cold path, once per stream and link change.
#[allow(clippy::disallowed_methods)]
pub(crate) fn captions(cues: &Cues, tracks: &[Track]) -> (Vec<CaptionSpan>, Vec<u64>) {
    let (mut spans, mut left_out) = (Vec::new(), Vec::new());
    for t in tracks.iter().filter(|t| is_caption(t)) {
        let Some(own) = cues.track(t.track_number) else {
            left_out.push(t.track_number);
            continue;
        };
        let times = own.times();
        for (i, (time, byte)) in points(own).enumerate() {
            let end = match own.duration_ns(i) {
                Some(d) => time.saturating_add(d),
                None => {
                    let next = times.get(i + 1).filter(|_| !overlaps(t));
                    next.map_or(time.saturating_add(CAPTION_REACH), |&n| n)
                }
            };
            spans.push((t.track_number, time, end.max(time), byte));
        }
    }
    (spans, left_out)
}

/// The caption tracks whose every cue places its block (`CueRelativePosition`). A pulled restart
/// reads their captions up at its point by the cue alone, so no restart goes back for them.
// Cold path, once per Cues.
#[allow(clippy::disallowed_methods)]
pub(crate) fn placed(cues: &Cues, tracks: &[Track]) -> Vec<u64> {
    let all = |t: &u64| cues.track(*t).is_some_and(|v| v.placed());
    tracks.iter().filter(|t| is_caption(t)).map(|t| t.track_number).filter(all).collect()
}

/// The most captions up at a restart that are read aside. Typeset ASS has hundreds up at once, a
/// Cues that names more is taken for a hostile one.
pub(crate) const UP_MAX: usize = 4096;

/// The blocks a restart at `byte` reads past of the `aside` tracks' captions still to show at
/// `point`, ascending by time. One up at the point, and one a remux stored ahead of its time,
/// both in a Cluster before `byte`. One without a duration is up as [`captions`] takes it. Of a
/// track that [`builds_on`] them the last [`SETS_BEFORE`] too, over or not.
// Cold path, once per restart.
#[allow(clippy::disallowed_methods)]
pub(crate) fn up_at(
    cues: &Cues,
    tracks: &[Track],
    ends: &[CueEnd],
    aside: &dyn Fn(u64) -> bool,
    byte: u64,
    point: u64,
) -> Vec<Ref> {
    let reach = |start: u64| start.saturating_add(CAPTION_REACH);
    let mut refs: Vec<Ref> = Vec::new();
    for v in cues.tracks().filter(|v| aside(v.track())) {
        let track = v.track();
        let own = tracks.iter().find(|t| t.track_number == track);
        let text = own.is_some_and(overlaps);
        let started = v.times().partition_point(|&t| t <= point);
        let sets = match own.is_some_and(builds_on) {
            true => sets_from(&v.times()[..started])..started,
            false => 0..0,
        };
        let within = v.times().partition_point(|&t| t < reach(point));
        for (i, (time_ns, cluster)) in points(v).take(within).enumerate() {
            let duration_ns = v.duration_ns(i);
            let end = match duration_ns {
                Some(d) => time_ns.saturating_add(d),
                None if text => reach(time_ns),
                None => cue_end(ends, track, time_ns).map_or(reach(time_ns), |end| end.0),
            };
            let shows = end > point || (sets.contains(&i) && reach(time_ns) >= point);
            if let Some(relative) = v.relative(i).filter(|_| cluster < byte && shows) {
                refs.push(Ref { track, time_ns, cluster, relative, duration_ns });
            }
        }
    }
    let mut refs = in_order(&refs);
    refs.dedup_by_key(|r| (r.cluster, r.relative));
    refs
}

/// Where the last [`SETS_BEFORE`] of `times` begin, each with every block cued at it.
fn sets_from(times: &[u64]) -> usize {
    (0..SETS_BEFORE).fold(times.len(), |end, _| match times[..end].last() {
        Some(&last) => times[..end].partition_point(|&time| time < last),
        None => 0,
    })
}

/// A caption cue as `(track, start, end)`, the end with whether its CueDuration states it.
pub(crate) type CueEnd = (u64, u64, Option<(u64, bool)>);

/// Every cue of every caption track by track then start, ending at its CueDuration, else at its
/// track's next cue, where a block that states no duration ends (section 5.1.3.5.3). A track's
/// last cue without a duration has no end.
// Cold path, once per Cues read.
#[allow(clippy::disallowed_methods)]
pub(crate) fn cue_ends(cues: &Cues, tracks: &[Track]) -> Vec<CueEnd> {
    let caption = |n: u64| tracks.iter().any(|t| t.track_number == n && is_caption(t));
    let mut ends: Vec<CueEnd> = Vec::new();
    // by track then start as the tables hold them
    for v in cues.tracks().filter(|v| caption(v.track())) {
        let end = |(i, &start): (usize, &u64)| {
            (v.track(), start, v.duration_ns(i).map(|d| (start.saturating_add(d), true)))
        };
        ends.extend(v.times().iter().enumerate().map(end));
    }
    ends.dedup_by_key(|&mut (track, start, _)| (track, start));
    for i in 1..ends.len() {
        let (track, start, _) = ends[i];
        let prev = &mut ends[i - 1];
        if prev.0 == track && prev.2.is_none() {
            prev.2 = Some((start, false));
        }
    }
    ends
}

/// The end of the caption cue of `track` at exactly `pts`, and whether it is stated. A block the
/// Cues do not name has none, its next cue may not be its next block.
pub(crate) fn cue_end(ends: &[CueEnd], track: u64, pts: u64) -> Option<(u64, bool)> {
    let at = ends.partition_point(|&(t, start, _)| (t, start) < (track, pts));
    let &(t, start, end) = ends.get(at)?;
    end.filter(|&(end, _)| t == track && start == pts && end > pts)
}

/// Where the first Cluster lies in `header`, its end without one, and the end of the Segment.
pub(crate) fn head_bounds(header: &[u8]) -> (u64, Option<u64>) {
    let mut heads = Heads::new(header);
    heads.by_ref().for_each(drop);
    (heads.cluster().unwrap_or(header.len()) as u64, heads.walk().segment_end())
}

/// The Lavf releases that cue every caption, `mkv_write_packet_internal` of matroskaenc.c takes any
/// subtitle for a keyframe in each FFmpeg release from 2.8 to 9.0.
const LAVF_CUES: std::ops::RangeInclusive<(u32, u32)> = (56, 40)..=(63, 1);
/// The first mkvmerge whose cues of captions are right. 6.0 began to write them, two of one time
/// had a wrong position before 7.0. `--cues` turns them off for a track whole.
const MKVMERGE_CUES: u32 = 7;
/// The MuxingApp of our own writer, `APP_NAME` in writer.rs.
const OURS: &[u8] = b"profluens-mkv";

/// Whether the Info in `head` names a muxer known to cue every block of a caption track it cues.
/// That is only recommended (RFC 9559 section 22.1), and nothing in the file says a block goes
/// without a cue. WritingApp may name a tool over another muxer, so it counts for mkvmerge alone
/// and beside the library mkvmerge writes with. Files of any other muxer are walked.
pub(crate) fn cues_every_caption(head: &[u8]) -> bool {
    use crate::mkv::ebml::id;
    let Some(app) = info_string(head, id::MUXING_APP) else { return false };
    if app == OURS {
        return true;
    }
    if app.starts_with(b"libebml v") {
        let tool = info_string(head, id::WRITING_APP).and_then(|t| t.strip_prefix(b"mkvmerge v"));
        return tool.and_then(release).is_some_and(|(major, _)| major >= MKVMERGE_CUES);
    }
    app.strip_prefix(b"Lavf").and_then(release).is_some_and(|lavf| LAVF_CUES.contains(&lavf))
}

/// The first two numbers of a version.
fn release(version: &[u8]) -> Option<(u32, u32)> {
    let until = |stop: fn(&u8) -> bool, text: &[u8]| text.iter().position(stop);
    let dot = until(|octet| *octet == b'.', version)?;
    let (major, minor) = (&version[..dot], &version[dot + 1..]);
    let minor = &minor[..until(|octet| !octet.is_ascii_digit(), minor).unwrap_or(minor.len())];
    let number = |digits: &[u8]| std::str::from_utf8(digits).ok()?.parse::<u32>().ok();
    Some((number(major)?, number(minor)?))
}

/// A string of the first Info in `head`.
fn info_string<'head>(head: &'head [u8], name: &[u8]) -> Option<&'head [u8]> {
    use crate::mkv::ebml::{UNSAID, child, id};
    let text = |body: &'head [u8]| {
        // a string may be padded with zeros
        let len = body.iter().position(|&octet| octet == 0).unwrap_or(body.len());
        &body[..len]
    };
    for head in Heads::new(head) {
        if head.id == name {
            return head.body.map(text); // of an Info entered
        }
        let Some(info) = head.body.filter(|_| head.id == id::INFO) else { continue };
        let mut at = 0;
        while let Ok(Some((id, body))) = child(info, &mut at, UNSAID) {
            if id == name {
                return Some(text(body));
            }
        }
        return None;
    }
    None
}

pub const MAX_GROWN: usize = 1 << 18;

/// Where the read stands for the grown index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Run {
    /// From the start of the file, no keyframe indexed yet.
    #[default]
    Start,
    /// After a jump, the stretch up to the next keyframe is not read.
    Broken,
    /// On from the indexed keyframe at this time.
    At(u64),
}

#[derive(Default)]
pub(crate) struct Grown {
    pub(crate) key: Option<u64>,
    cluster: Option<u64>,
    pub(crate) entries: Vec<IndexEntry>,
    /// Ascending times of the entries the stretch before was not read, see `Index::unread`.
    unread: Vec<u64>,
    run: Run,
    pub(crate) published: usize,
    /// A stretch not read was read since the last publication.
    closed: bool,
    /// The widest gap between keyframes read side by side up to [`SPACING_SEEN_MAX`], 0 before
    /// two.
    spacing: u64,
}

/// The step between publications doubles up to this and is half of what is published past it.
pub(crate) const GROWN_EVERY: usize = 64;

/// Neighbouring keyframes further apart are taken for a stretch not read, not for the spacing.
pub(crate) const SPACING_SEEN_MAX: u64 = 20_000_000_000;

/// How far ahead of its target a seek to an estimated byte aims, the keyframe spacing read and a
/// second for the reorder of presentation behind decode, at most [`BACK_MAX`], [`BACK_UNKNOWN`]
/// before any. Chosen, not measured.
pub(crate) const BACK_MAX: u64 = 11_000_000_000;
pub(crate) const BACK_UNKNOWN: u64 = 5_000_000_000;
pub(crate) const REORDER: u64 = 1_000_000_000;

/// The furthest a seek to an estimated byte goes back of its target for a keyframe, about double
/// the way each try. One further back costs a read of all between and is not started at, video then
/// starts at the next. Four times 250 pictures at 25 a second, a common widest spacing.
pub(crate) const BACK_FAR: u64 = 40_000_000_000;

impl Grown {
    /// An index of the keyframes of `key`, with nothing read.
    pub(crate) fn of(key: u64) -> Grown {
        Grown { key: Some(key), ..Grown::default() }
    }

    pub(crate) fn cluster(&mut self, byte: u64) {
        self.cluster = Some(byte);
    }

    /// Reading goes on elsewhere, `start` at the start of the file.
    pub(crate) fn jump(&mut self, start: bool) {
        self.run = if start { Run::Start } else { Run::Broken };
        self.cluster = None;
    }

    pub(crate) fn block(&mut self, track: u64, pts_ns: u64, keyframe: bool) -> bool {
        if !keyframe || self.key != Some(track) {
            return false;
        }
        let Some(byte) = self.cluster.take() else {
            return false;
        };
        let at = self.entries.partition_point(|e| e.time_ns < pts_ns);
        let next = self.entries.get(at);
        if next.is_some_and(|e| (e.time_ns, e.byte) == (pts_ns, byte)) {
            if self.read(at, pts_ns)
                && let Ok(n) = self.unread.binary_search(&pts_ns)
            {
                self.unread.remove(n);
                self.closed = true;
            }
            return false;
        }
        let after = next.is_some_and(|e| e.time_ns == pts_ns || e.byte <= byte);
        let before =
            at.checked_sub(1).and_then(|n| self.entries.get(n)).is_some_and(|e| e.byte >= byte);
        if after || before || self.entries.len() >= MAX_GROWN {
            // a keyframe left out, the stretch read on from it joins no entry
            self.run = Run::Broken;
            return false;
        }
        // a stretch read whole holds the keyframes inside it
        let whole = next.is_some_and(|e| self.unread.binary_search(&e.time_ns).is_err());
        if !self.read(at, pts_ns) && !whole {
            let n = self.unread.partition_point(|&t| t < pts_ns);
            self.unread.insert(n, pts_ns);
        }
        self.entries.insert(at, IndexEntry::key(pts_ns, byte));
        // The first at once, a file without a Duration seeks by the entries alone. Every publish
        // clones the whole index, so the step grows with it, or a long walk of tiny Clusters
        // copies it quadratically.
        let step = self.published.clamp(1, GROWN_EVERY).max(self.published / 2);
        self.entries.len() >= self.published + step
    }

    /// The keyframe at `time` is read as entry `at`. True when the read came on to it from the
    /// entry before, or the start for the first, the stretch between then read.
    fn read(&mut self, at: usize, time: u64) -> bool {
        let from = at.checked_sub(1).map_or(Run::Start, |n| Run::At(self.entries[n].time_ns));
        let on = self.run == from;
        if let Run::At(before) = from
            && on
            && time - before <= SPACING_SEEN_MAX
        {
            self.spacing = self.spacing.max(time - before);
        }
        self.run = Run::At(time);
        on
    }

    /// How far ahead of its target a seek to an estimated byte aims, so a keyframe comes at or
    /// before the target.
    pub(crate) fn back(&self) -> u64 {
        match self.spacing {
            0 => BACK_UNKNOWN,
            s => (s + REORDER).min(BACK_MAX),
        }
    }

    /// The byte and time of the last keyframe read at or before `ns`.
    pub(crate) fn before(&self, ns: u64) -> Option<(u64, u64)> {
        let after = self.entries.partition_point(|e| e.time_ns <= ns);
        after.checked_sub(1).map(|n| (self.entries[n].byte, self.entries[n].time_ns))
    }

    /// Whether `byte` is an entry's, a keyframe's Cluster rather than an estimate.
    pub(crate) fn keyed(&self, byte: u64) -> bool {
        self.entries.binary_search_by_key(&byte, |e| e.byte).is_ok()
    }

    /// Drops the entries at the times `near` names, a stretch through one not read stays not
    /// read. True when one went.
    pub(crate) fn drop_near(&mut self, near: impl Fn(u64) -> bool) -> bool {
        let (n, mut carry) = (self.entries.len(), false);
        for e in &self.entries {
            match (near(e.time_ns), self.unread.binary_search(&e.time_ns)) {
                (true, Ok(k)) => {
                    self.unread.remove(k);
                    carry = true;
                }
                (true, Err(_)) => {}
                (false, Err(k)) if carry => {
                    self.unread.insert(k, e.time_ns);
                    carry = false;
                }
                (false, _) => carry = false,
            }
        }
        self.entries.retain(|e| !near(e.time_ns));
        self.entries.len() < n
    }

    pub(crate) fn unpublished(&self) -> bool {
        self.entries.len() != self.published || self.closed
    }

    /// The entries and the stretches not read, counted as published.
    // Cold path, one copy per publication.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn publish(&mut self) -> (Vec<IndexEntry>, Vec<u64>) {
        (self.published, self.closed) = (self.entries.len(), false);
        (self.entries.clone(), self.unread.clone())
    }
}

/// The byte of `ns` by the bytes and times of two places around it.
pub(crate) fn between(from: (u64, u64), to: (u64, u64), ns: u64) -> u64 {
    let span = u128::from(to.1.saturating_sub(from.1).max(1));
    let into = u128::from(ns.saturating_sub(from.1)).min(span);
    from.0 + (into * u128::from(to.0.saturating_sub(from.0)) / span) as u64
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mkv::reader::Cue;

    const S: u64 = 1_000_000_000;

    #[test]
    fn a_track_of_an_unknown_codec_is_a_caption_by_its_id_alone() {
        for (codec, caption) in [
            ("S_NOBODY/KNOWS", true),
            ("D_WEBVTT/SUBTITLES", true),
            ("A_NOBODY/KNOWS", false),
            ("V_NOBODY/KNOWS", false),
        ] {
            assert_eq!(is_caption(&track(1, codec)), caption, "{codec}");
        }
    }

    #[test]
    fn only_a_muxer_shown_to_cue_every_caption_is_taken_at_its_cues() {
        use crate::mkv::ebml::{self, id};
        let head = |app: &str, writing: &str| {
            let (mut info, mut segment) = (Vec::new(), Vec::new());
            ebml::write_string(&mut info, id::WRITING_APP, writing);
            ebml::write_string(&mut info, id::MUXING_APP, app);
            ebml::write_binary(&mut segment, id::INFO, &info);
            let mut head = Vec::new();
            ebml::write_binary(&mut head, id::EBML, &[]);
            ebml::write_id(&mut head, id::SEGMENT);
            ebml::write_unknown_size(&mut head);
            [head, segment].concat()
        };
        for app in ["profluens-mkv", "Lavf56.40.101", "Lavf62.12.102", "Lavf63.1.102\0\0"] {
            assert!(cues_every_caption(&head(app, "")), "{app}");
        }
        let library = "libebml v1.4.5 + libmatroska v1.7.1";
        for tool in ["mkvmerge v7.0.0 ('Where We Going') 64bit", "mkvmerge v102.0 ('A') 64-bit"] {
            assert!(cues_every_caption(&head(library, tool)), "{tool}");
            assert!(!cues_every_caption(&head("another", tool)), "{tool}");
        }
        for tool in ["", "mkvmerge v6.9.1 ('B') 64bit", "mkvmerge v", "mkvmerge v7", "tool v9.0"] {
            assert!(!cues_every_caption(&head(library, tool)), "{tool}");
        }
        let others = [
            "",
            "Lavf",
            "Lavf63",
            "Lavf56.39.100",
            "Lavf55.99.100",
            "Lavf63.2.100",
            "Lavf163.1.100",
            "libebml v1.4.5 + libmatroska v1.7.1",
        ];
        for app in others {
            assert!(!cues_every_caption(&head(app, "Lavf63.1.102")), "{app}");
        }
        let whole = head("Lavf63.1.102", "");
        assert!((0..whole.len()).all(|cut| !cues_every_caption(&whole[..cut])));
        #[cfg(feature = "mkv_mux")]
        assert_eq!(OURS, crate::mkv::writer::APP_NAME.as_bytes());
    }

    fn cue_entries(
        cues: &[Cue],
        tracks: &[Track],
        linked: &dyn Fn(u64) -> bool,
        tick: u64,
    ) -> Vec<IndexEntry> {
        super::cue_entries(&Cues::of(cues), tracks, linked, tick)
    }

    fn track(track_number: u64, codec: &str) -> Track {
        Track {
            track_number,
            codec_id: codec.into(),
            codec_private: Vec::new(),
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            language: String::new(),
            name: String::new(),
            flag_default: true,
            flag_forced: false,
            disposition: Default::default(),
            sampling_frequency: 48_000.0,
            output_sampling_frequency: 0.0,
            channels: 2,
            bit_depth: 0,
            pixel_width: 0,
            pixel_height: 0,
            crop: Default::default(),
            display_width: 0,
            display_height: 0,
            display_unit: 0,
            rotation: 0,
            uid: 0,
            bitrate: 0,
            colour_matrix: 2,
            colour_range: 0,
            colour_transfer: 2,
            colour_primaries: 2,
            hdr: Default::default(),
            chroma_siting: (0, 0),
            dovi: None,
            t35_add_id: 4,
            default_duration_ns: None,
            decode_timed: false,
            coding: Default::default(),
        }
    }

    fn cue(track: u64, time_ns: u64, byte: u64, duration_ns: Option<u64>) -> Cue {
        Cue { time_ns, track, byte, duration_ns, relative: None }
    }

    fn film(audio_cued: bool) -> (Vec<Cue>, Vec<Track>) {
        let mut cues: Vec<Cue> =
            (0..8).map(|n| cue(1, n * 2 * S, 1_000 + n * 1_000, None)).collect();
        if audio_cued {
            cues.extend((0..16).map(|n| cue(2, n * S, 1_000 + n * 500, None)));
        }
        cues.sort_by_key(|c| c.time_ns);
        (cues, vec![track(1, "V_VP9"), track(2, "A_OPUS")])
    }

    fn restarts(entries: &[IndexEntry]) -> Vec<(u64, u64)> {
        entries.iter().map(|e| (e.restart, e.restart_ns / (S / 10))).collect()
    }

    #[test]
    fn the_entries_are_the_video_keyframes_and_the_audio_restarts_the_entry_before() {
        let (cues, tracks) = film(false);
        let lead = audio_lead(&tracks[1], 1_000_000);
        assert!(lead > 0 && lead < S, "{lead}");
        let entries = cue_entries(&cues, &tracks, &|n| n == 2, 1_000_000);
        let keys: Vec<(u64, u64)> = entries.iter().map(|e| (e.time_ns, e.byte)).collect();
        assert_eq!(keys, (0..8).map(|n| (n * 2 * S, 1_000 + n * 1_000)).collect::<Vec<_>>());
        let want: Vec<(u64, u64)> = (0..8u64)
            .map(|n| (1_000 + n.saturating_sub(1) * 1_000, n.saturating_sub(1) * 20))
            .collect();
        assert_eq!(restarts(&entries), want);
        let silent = cue_entries(&cues, &tracks, &|_| false, 1_000_000);
        assert!(
            silent.iter().all(|e| (e.restart, e.restart_ns) == (e.byte, e.time_ns)),
            "{silent:?}"
        );
    }

    /// Beside linked video an audio track with a short pre-roll restarts at the keyframe, one
    /// with a long one and an audio only run go back for their lead.
    #[test]
    fn short_pre_roll_audio_beside_video_restarts_at_the_keyframe() {
        let (cues, mut tracks) = film(false);
        let keys: Vec<(u64, u64)> = (0..8u64).map(|n| (1_000 + n * 1_000, n * 20)).collect();
        for codec in ["A_AC3", "A_EAC3", "A_AAC", "A_DTS", "A_FLAC"] {
            tracks[1] = track(2, codec);
            let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
            assert_eq!(restarts(&entries), keys, "{codec} beside video");
            let alone = cue_entries(&cues, &tracks, &|n| n == 2, 1_000_000);
            assert_ne!(restarts(&alone), keys, "{codec} alone keeps its lead");
        }
        for codec in ["A_OPUS", "A_MPEG/L3", "A_VORBIS", "A_TRUEHD", "A_MLP"] {
            tracks[1] = track(2, codec);
            let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
            assert_ne!(restarts(&entries), keys, "{codec} keeps its pre-roll");
        }
    }

    /// Each entry restarts where a search of the audio's cues for its lead finds it.
    #[test]
    fn generated_audio_cues_restart_each_entry_where_a_search_does() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut below = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let tick = 1_000_000;
        for round in 0..200 {
            let (mut cues, video) = (Vec::new(), round % 3 > 0);
            for number in 1..=3 {
                let (mut time, mut byte) = (below(S), 1_000 + below(1_000));
                for _ in 0..below(60) {
                    cues.push(cue(number, time, byte, None));
                    time += below(3) * below(S / 10);
                    byte += below(PRE_ROLL_BYTES);
                }
            }
            cues.sort_by_key(|cue| cue.time_ns);
            let tracks = [track(1, "V_VP9"), track(2, "A_OPUS"), track(3, "A_VORBIS")];
            let linked = |number: u64| number > 1 || video;
            let list = |number: u64| -> Vec<(u64, u64)> {
                cues.iter()
                    .filter(|cue| cue.track == number)
                    .map(|cue| (cue.time_ns, cue.byte))
                    .collect()
            };
            let entries = cue_entries(&cues, &tracks, &linked, tick);
            let keys: Vec<(u64, u64)> =
                entries.iter().map(|entry| (entry.time_ns, entry.byte)).collect();
            for entry in &entries {
                let mut earliest = (entry.time_ns, entry.byte);
                for track in &tracks[1..] {
                    let own = Some(list(track.track_number)).filter(|own| !own.is_empty());
                    let own = own.unwrap_or_else(|| keys.clone());
                    let from = entry.time_ns.saturating_sub(audio_lead(track, tick));
                    let found = own[..own.partition_point(|cue| cue.0 <= from)].last().copied();
                    let near = |cue: &(u64, u64)| {
                        !video || entry.byte.saturating_sub(cue.1) <= PRE_ROLL_BYTES
                    };
                    earliest = found.filter(near).map_or(earliest, |found| earliest.min(found));
                }
                let want = restart_of(earliest, entry.time_ns, entry.byte);
                assert_eq!((entry.restart_ns, entry.restart), want, "round {round}");
            }
        }
    }

    /// Video keys 2 s apart at `bytes` beside an uncued audio track of `codec`.
    fn spaced(bytes: &[u64], codec: &str) -> (Vec<Cue>, Vec<Track>) {
        let cues = bytes.iter().zip(0..).map(|(&b, n)| cue(1, n * 2 * S, b, None)).collect();
        (cues, vec![track(1, "V_VP9"), track(2, codec)])
    }

    fn own(entries: &[IndexEntry]) -> Vec<(u64, u64)> {
        entries.iter().map(|e| (e.byte, e.time_ns)).collect()
    }

    fn back(entries: &[IndexEntry]) -> Vec<(u64, u64)> {
        entries.iter().map(|e| (e.restart, e.restart_ns)).collect()
    }

    const LONG: [&str; 5] = ["A_OPUS", "A_VORBIS", "A_MPEG/L3", "A_TRUEHD", "A_MLP"];

    #[test]
    fn long_pre_roll_beside_video_goes_back_only_within_the_cap() {
        for (gap, steps) in [(PRE_ROLL_BYTES + 1, false), (PRE_ROLL_BYTES, true), (8 << 20, false)]
        {
            let bytes: Vec<u64> = (0..6).map(|n| 4_000 + n * gap).collect();
            for codec in LONG {
                let (cues, tracks) = spaced(&bytes, codec);
                let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
                let want: Vec<(u64, u64)> = match steps {
                    false => own(&entries),
                    true => (0..6).map(|n: usize| own(&entries)[n.saturating_sub(1)]).collect(),
                };
                assert_eq!(back(&entries), want, "{codec}, keys {gap} bytes apart");
            }
        }
    }

    #[test]
    fn entries_under_the_cap_step_back_and_those_over_it_do_not() {
        let gaps = [1_000, PRE_ROLL_BYTES + 1, 300_000, 3 << 20, PRE_ROLL_BYTES];
        let mut bytes = vec![4_000];
        for g in gaps {
            bytes.push(bytes[bytes.len() - 1] + g);
        }
        for codec in LONG {
            let (cues, tracks) = spaced(&bytes, codec);
            let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
            let keys = own(&entries);
            let want = [keys[0], keys[0], keys[2], keys[2], keys[4], keys[4]];
            assert_eq!(back(&entries), want, "{codec}");
        }
    }

    #[test]
    fn audio_alone_keeps_its_lead_past_the_cap() {
        let bytes: Vec<u64> = (0..4).map(|n| 4_000 + n * (8 << 20)).collect();
        for codec in LONG {
            let (cues, tracks) = spaced(&bytes, codec);
            let entries = cue_entries(&cues, &tracks, &|n| n == 2, 1_000_000);
            let keys = own(&entries);
            assert_eq!(back(&entries), [keys[0], keys[0], keys[1], keys[2]], "{codec}");
        }
    }

    /// An audio cue before the key in time but past it in the file, Cues out of byte order,
    /// keeps its stamp and restarts at the key's Cluster, never past it.
    #[test]
    fn a_restart_stays_at_or_before_its_keyframe_when_the_cues_are_out_of_byte_order() {
        let cues = [cue(1, 10 * S, 1_000_000, None), cue(2, 9 * S, 2_000_000, None)];
        let tracks = [track(1, "V_VP9"), track(2, "A_OPUS")];
        let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
        let key = entries.iter().find(|entry| entry.time_ns == 10 * S).unwrap();
        assert_eq!((key.restart, key.restart_ns), (1_000_000, 9 * S));
    }

    /// An audio cue in the cap is gone back to, one past it is not.
    #[test]
    fn an_audio_cue_of_its_own_beside_video_is_taken_within_the_cap() {
        let gap = 4 * PRE_ROLL_BYTES;
        let (mut cues, tracks) =
            spaced(&(0..6).map(|n| 4_000 + n * gap).collect::<Vec<_>>(), "A_OPUS");
        let near = |n: u64| if n.is_multiple_of(2) { 1_000 } else { PRE_ROLL_BYTES + 1 };
        cues.extend((1..6).map(|n| cue(2, n * 2 * S - S / 2, 4_000 + n * gap - near(n), None)));
        cues.sort_by_key(|c| c.time_ns);
        let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
        let want: Vec<(u64, u64)> = (0..6u64)
            .map(|n| match n {
                0 | 1 | 3 | 5 => (4_000 + n * gap, n * 2 * S),
                n => (4_000 + n * gap - 1_000, n * 2 * S - S / 2),
            })
            .collect();
        assert_eq!(back(&entries), want);
    }

    /// A caption has a cap of its own past the audio's, a key over it below the block's key
    /// restarts at itself.
    #[test]
    fn a_caption_goes_back_past_the_audio_cap_within_its_own() {
        let gap = 8 << 20;
        let (mut cues, mut tracks) =
            spaced(&(0..8).map(|n| 4_000 + n * gap).collect::<Vec<_>>(), "A_OPUS");
        tracks.push(track(3, "S_TEXT/UTF8"));
        cues.push(cue(3, 55 * S / 10, 4_000 + 2 * gap + 10, Some(4 * S)));
        cues.sort_by_key(|c| c.time_ns);
        let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
        let keys = own(&entries);
        assert!(gap > PRE_ROLL_BYTES && gap == CAPTION_BYTES);
        let want = [keys[0], keys[1], keys[2], keys[2], keys[4], keys[5], keys[6], keys[7]];
        assert_eq!(back(&entries), want);

        let (cues, mut tracks) =
            spaced(&(0..20).map(|n| 4_000 + n * gap).collect::<Vec<_>>(), "A_OPUS");
        tracks.push(track(3, "S_TEXT/UTF8"));
        let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
        let keys = own(&entries);
        let want: Vec<(u64, u64)> = (0..20).map(|n: usize| keys[n.saturating_sub(1)]).collect();
        assert_eq!(back(&entries), want, "an uncued caption track goes back within the cap");
    }

    #[test]
    fn an_audio_track_with_cues_of_its_own_restarts_at_its_cue() {
        let (cues, tracks) = film(true);
        let entries = cue_entries(&cues, &tracks, &|n| n == 2, 1_000_000);
        assert_eq!(entries.len(), 8, "the audio's cues are no entries");
        let want: Vec<(u64, u64)> = (0..8u64)
            .map(|n| match n {
                0 => (1_000, 0),
                n => (1_000 + (2 * n - 1) * 500, (2 * n - 1) * 10),
            })
            .collect();
        assert_eq!(restarts(&entries), want);
    }

    /// The Cues say nothing of what is up on a caption track they leave out, so every entry
    /// goes back the reach for it, and none while the track is not linked.
    #[test]
    fn an_uncued_caption_track_restarts_the_reach_before_every_entry() {
        let cues: Vec<Cue> = (0..20).map(|n| cue(1, n * 2 * S, 1_000 + n * 1_000, None)).collect();
        let tracks = vec![track(1, "V_VP9"), track(2, "A_OPUS"), track(3, "S_TEXT/UTF8")];
        let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
        let want: Vec<(u64, u64)> = (0..20u64)
            .map(|n| {
                let k = (n * 2 * S).saturating_sub(CAPTION_REACH) / (2 * S);
                (1_000 + k * 1_000, k * 20)
            })
            .collect();
        assert_eq!(restarts(&entries), want);
        let unlinked = cue_entries(&cues, &tracks, &|n| n == 1, 1_000_000);
        assert!(unlinked.iter().all(|e| (e.restart, e.restart_ns) == (e.byte, e.time_ns)));
    }

    #[test]
    fn a_caption_on_screen_restarts_at_the_entry_below_its_block() {
        let (mut cues, mut tracks) = film(false);
        tracks.push(track(3, "S_TEXT/UTF8"));
        cues.push(cue(3, 55 * S / 10, 3_400, Some(4 * S)));
        cues.push(cue(3, 11 * S, 6_100, Some(60 * S)));
        cues.sort_by_key(|c| c.time_ns);
        let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
        assert_eq!(entries.len(), 8, "the captions' cues are no entries");
        let at = |n: usize| (entries[n].restart, entries[n].restart_ns / (S / 10));
        assert_eq!(at(2), (3_000, 40), "4 s, nothing up");
        assert_eq!(at(3), (3_000, 40), "6 s, the caption from 5.5 is up");
        assert_eq!(at(4), (3_000, 40), "8 s, still up");
        assert_eq!(at(5), (6_000, 100), "10 s, gone, the keyframe's own");
        assert_eq!(
            at(6),
            (6_000, 100),
            "12 s, the long one from 11 is up, in the Cluster of the keyframe at ten"
        );
        let hidden = cue_entries(&cues, &tracks, &|_| false, 1_000_000);
        assert_eq!((hidden[3].restart, hidden[3].restart_ns), (4_000, 6 * S));
    }

    /// A caption cue without a duration, a bitmap composition, is up until its track's next cue,
    /// the last one for the reach.
    #[test]
    fn a_caption_cue_without_a_duration_is_up_until_the_next() {
        let (mut cues, mut tracks) = film(false);
        tracks.push(track(3, "S_HDMV/PGS"));
        cues.push(cue(3, 55 * S / 10, 3_400, None));
        cues.push(cue(3, 9 * S, 5_600, None));
        cues.sort_by_key(|c| c.time_ns);
        let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
        let at = |n: usize| (entries[n].restart, entries[n].restart_ns / (S / 10));
        assert_eq!(at(2), (3_000, 40), "4 s, nothing up");
        assert_eq!(at(3), (3_000, 40), "6 s, the composition from 5.5 is up");
        assert_eq!(at(4), (3_000, 40), "8 s, still up");
        assert_eq!(at(5), (5_000, 80), "10 s, the one from 9 replaced it, under the key at 8");
        assert_eq!(at(7), (5_000, 80), "14 s, the last one is up for the reach");
    }

    /// Texts overlap, so one without a CueDuration is up for the reach whatever comes next.
    #[test]
    fn a_text_cue_without_a_duration_is_up_past_the_next() {
        for codec in ["S_TEXT/UTF8", "S_TEXT/ASS", "S_TEXT/WEBVTT"] {
            let (mut cues, mut tracks) = film(false);
            tracks.push(track(3, codec));
            let placed = |time, byte| Cue { relative: Some(7), ..cue(3, time, byte, None) };
            cues.extend([placed(55 * S / 10, 3_400), placed(9 * S, 5_600)]);
            cues.sort_by_key(|c| c.time_ns);
            let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
            assert_eq!(entries[2].restart_ns, 4 * S, "4 s, nothing up");
            for entry in &entries[3..] {
                let from = (entry.restart, entry.restart_ns);
                assert_eq!(from, (3_000, 4 * S), "{codec} at {}", entry.time_ns);
            }
            let packed = Cues::of(&cues);
            let ends = cue_ends(&packed, &tracks);
            let up = |at| up_at(&packed, &tracks, &ends, &|n| n == 3, 7_000, at).len();
            assert_eq!([up(12 * S), up(255 * S / 10), up(29 * S)], [2, 1, 0], "{codec}");
        }
    }

    #[test]
    fn a_caption_block_ends_at_its_tracks_next_cue_the_last_without_one() {
        let (mut cues, mut tracks) = film(false);
        tracks.push(track(3, "S_HDMV/PGS"));
        tracks.push(track(4, "S_TEXT/UTF8"));
        cues.push(cue(3, 55 * S / 10, 3_400, None));
        cues.push(cue(3, 9 * S, 5_600, None));
        cues.push(cue(4, 6 * S, 4_000, Some(S / 2)));
        cues.push(cue(4, 7 * S, 4_500, None));
        cues.sort_by_key(|c| c.time_ns);
        let ends = cue_ends(&Cues::of(&cues), &tracks);
        assert_eq!(
            cue_end(&ends, 3, 55 * S / 10),
            Some((9 * S, false)),
            "up until the next composition"
        );
        assert_eq!(cue_end(&ends, 3, 9 * S), None, "the last one");
        assert_eq!(cue_end(&ends, 4, 6 * S), Some((65 * S / 10, true)), "its CueDuration");
        assert_eq!(cue_end(&ends, 4, 7 * S), None, "another track's cue is not its end");
        assert_eq!(cue_end(&ends, 3, 6 * S), None, "a block the Cues do not name");
        assert_eq!(cue_end(&ends, 1, 2 * S), None, "video is no caption");
    }

    /// A remux stores a bitmap block ahead of its time, so a caption starting between a key and
    /// the next may lie before the key's Cluster, and is gone back for from that key on.
    #[test]
    fn a_caption_starting_before_the_next_key_restarts_at_the_key_below_its_block() {
        let (mut cues, mut tracks) = film(false);
        tracks.push(track(3, "S_HDMV/PGS"));
        cues.push(cue(3, 65 * S / 10, 3_400, Some(3 * S)));
        cues.sort_by_key(|c| c.time_ns);
        let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
        let at = |n: usize| (entries[n].restart, entries[n].restart_ns / (S / 10));
        assert_eq!(at(2), (3_000, 40), "4 s, the key below the block is its own");
        assert_eq!(at(3), (3_000, 40), "6 s, the caption from 6.5 is stored before this key");
        assert_eq!(at(4), (3_000, 40), "8 s, still up");
        assert_eq!(at(5), (6_000, 100), "10 s, gone");
    }

    #[test]
    fn a_caption_up_longer_than_the_reach_is_not_gone_back_for() {
        let (mut cues, mut tracks) = film(false);
        tracks.push(track(3, "S_TEXT/UTF8"));
        cues.extend((8..20).map(|n| cue(1, n * 2 * S, 1_000 + n * 1_000, None)));
        cues.push(cue(3, S, 1_500, Some(60 * S)));
        cues.sort_by_key(|c| c.time_ns);
        let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
        assert_eq!(entries[10].restart, 1_000, "20 s up, the reach");
        assert_eq!(entries[11].restart, entries[11].byte, "22 s up, past it");
    }

    /// What a scan per key would take minutes over, half keys and half captions up for long
    /// inside one reach, with the restart checked against the rule stated plainly.
    #[test]
    fn a_cues_of_many_keys_and_captions_indexes_in_one_sweep() {
        const N: u64 = 60_000;
        let mut cues: Vec<Cue> =
            (0..N).map(|n| cue(1, n * S / 10, 1_000 + n * 1_000, None)).collect();
        // Every caption starts within the reach of every later key for a while, bytes shuffled.
        cues.extend((0..N).map(|n| {
            let byte = 1_000 + ((n * 7_919) % N) * 1_000;
            cue(3, n * S / 10 + 1, byte, Some(15 * S))
        }));
        cues.sort_by_key(|c| c.time_ns);
        let tracks = vec![track(1, "V_VP9"), track(3, "S_TEXT/UTF8")];
        let entries = cue_entries(&cues, &tracks, &|n| n == 3, 1_000_000);
        assert_eq!(entries.len(), N as usize);
        let check = |n: u64| {
            let e = &entries[n as usize];
            let time = e.time_ns;
            let reach = time.saturating_sub(CAPTION_REACH);
            let up = cues
                .iter()
                .filter(|c| c.track == 3 && c.time_ns >= reach && c.time_ns <= time)
                .filter(|c| time < c.time_ns + 15 * S)
                .map(|c| c.byte)
                .min();
            let want = up.map_or(e.byte, |block| {
                cues.iter()
                    .filter(|c| c.track == 1 && c.byte <= block)
                    .map(|c| c.byte)
                    .max()
                    .unwrap_or(e.byte)
            });
            assert_eq!(e.restart, want.min(e.byte), "key {n}");
        };
        [0, 1, 99, 1_000, 12_345, N / 2, N - 151, N - 1].into_iter().for_each(check);
    }

    /// Keys 10 ms apart and each over [`CAPTION_BYTES`] past the one before, 2000 in every
    /// reach, beside an uncued caption track. A scan per key back the reach was 4e7 steps
    /// here and 4e10 on a crafted 32 MiB Cues.
    #[test]
    fn an_uncued_caption_track_goes_back_in_steps_near_the_key_count() {
        const N: u64 = 20_000;
        let cues: Vec<Cue> =
            (0..N).map(|n| cue(1, n * S / 100, 1_000 + n * (CAPTION_BYTES + 1), None)).collect();
        let tracks = vec![track(1, "V_VP9"), track(3, "S_TEXT/UTF8")];
        UNCUED_STEPS.with(|steps| steps.set(0));
        let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
        let steps = UNCUED_STEPS.with(std::cell::Cell::get);
        assert_eq!(entries.len(), N as usize);
        assert!(entries.iter().all(|e| (e.restart, e.restart_ns) == (e.byte, e.time_ns)));
        // a push, a pop and a binary search over the keys per key
        assert!(steps <= 32 * N, "{steps} steps for {N} keys");
    }

    /// A splitmix64 step.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = *state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    /// Seeded Cues over a minute on 250 ms steps, so times repeat, in any order, with bytes
    /// near and far within and past the caps and out of time order.
    fn random_cues(state: &mut u64, cued: &[u64]) -> Vec<Cue> {
        let count = 4 + next(state) % 60;
        let far = 3 * CAPTION_BYTES;
        (0..count)
            .map(|_| {
                let track = cued[(next(state) % cued.len() as u64) as usize];
                let time_ns = (next(state) % 240) * S / 4;
                // on grids of the caps too, so a byte lies right on one from another
                let byte = match next(state) % 4 {
                    0 => (next(state) % 8) * (PRE_ROLL_BYTES / 2),
                    1 => (next(state) % 12) * (CAPTION_BYTES / 4),
                    2 => next(state) % (2 * PRE_ROLL_BYTES),
                    _ => next(state) % far,
                };
                let duration_ns = next(state).is_multiple_of(2).then(|| (next(state) % 30) * S);
                cue(track, time_ns, byte, duration_ns)
            })
            .collect()
    }

    /// The new [`cue_entries_of`] gives what the scan per key gave, on seeded Cues with and
    /// without video, captions cued and left out, and keys from every track.
    #[test]
    fn cue_entries_match_the_scan_per_key_on_random_cues() {
        let tracks = vec![
            track(1, "V_VP9"),
            track(2, "A_OPUS"),
            track(3, "S_TEXT/UTF8"),
            track(4, "S_HDMV/PGS"),
            track(5, "A_AAC"),
            track(6, "S_TEXT/ASS"),
        ];
        let mut state = 7;
        let mut uncued_runs = 0;
        for seed in 0..400 {
            // a mask over the six tracks for those the Cues name, the rest left out
            let named = next(&mut state) % 64;
            let cued: Vec<u64> = (1..=6).filter(|t| named & (1 << (t - 1)) != 0).collect();
            if cued.is_empty() {
                continue;
            }
            let cues = Cues::of(&random_cues(&mut state, &cued));
            let (spans, left_out) = captions(&cues, &tracks);
            for _ in 0..4 {
                let mask = next(&mut state) % 64;
                let linked = |t: u64| (1..=6).contains(&t) && mask & (1 << (t - 1)) != 0;
                let key = key_track(&cues, &tracks, &linked);
                uncued_runs += usize::from(left_out.iter().any(|&t| linked(t)));
                let args = (&spans[..], &left_out[..]);
                let got = cue_entries_of(&cues, &tracks, args, key, &linked, (1_000_000, u64::MAX));
                let want = cue_entries_before(&cues, &tracks, args, key, &linked, 1_000_000);
                assert_eq!(got, want, "seed {seed} named {named:b} linked {mask:b}");
            }
        }
        assert!(uncued_runs > 200, "{uncued_runs} runs with an uncued caption linked");
    }

    /// [`cue_entries_of`] as it was, an uncued caption track scanning back the reach per key.
    fn cue_entries_before(
        cues: &Cues,
        tracks: &[Track],
        (spans, left_out): (&[CaptionSpan], &[u64]),
        key: Option<u64>,
        linked: &dyn Fn(u64) -> bool,
        tick: u64,
    ) -> Vec<IndexEntry> {
        let of = |track: u64| cues.track(track).into_iter().flat_map(points);
        let mut keys: Vec<(u64, u64)> = match key {
            Some(k) => of(k).collect(),
            None => cues.iter().map(|c| (c.time_ns, c.byte)).collect(),
        };
        keys.dedup_by_key(|k| k.0);
        let on = |t: &&Track| linked(t.track_number);
        let video = tracks.iter().filter(on).any(|t| is_video_family(family_for(&t.codec_id)));
        let audio: Vec<(Vec<(u64, u64)>, u64)> = tracks
            .iter()
            .filter(on)
            .filter(|t| is_audio_family(family_for(&t.codec_id)))
            .filter(|t| !video || lead_of(t).pre_roll > SHORT_PRE_ROLL)
            .map(|t| (of(t.track_number).collect(), audio_lead(t, tick)))
            .collect();
        let mut captions: Vec<(u64, u64, u64)> = spans
            .iter()
            .filter(|c| linked(c.0))
            .map(|&(_, start, end, byte)| (start, end, byte))
            .collect();
        captions.sort_unstable();
        let uncued = left_out.iter().any(|&t| linked(t));
        let floor = |list: &[(u64, u64)], ns: u64| {
            list[..list.partition_point(|p| p.0 <= ns)].last().copied()
        };
        let mut by_byte: Vec<(u64, u64)> = keys.iter().map(|&(t, b)| (b, t)).collect();
        by_byte.sort_unstable();
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_by_key(|&i| keys[i].0);
        let mut text: Vec<Option<(u64, u64)>> = vec![None; keys.len()];
        let mut up: BinaryHeap<Reverse<(u64, u64, u64)>> = BinaryHeap::new();
        let mut next = 0;
        for (n, &i) in order.iter().enumerate() {
            let time = keys[i].0;
            let until = order.get(n + 1).map_or(u64::MAX, |&k| keys[k].0);
            while let Some(&(start, end, byte)) = captions.get(next).filter(|c| c.0 < until) {
                up.push(Reverse((byte, start, end)));
                next += 1;
            }
            let reach = time.saturating_sub(CAPTION_REACH);
            let byte = keys[i].1;
            let below = |block: u64| {
                let n = by_byte.partition_point(|k| k.0 <= block);
                by_byte[..n].last().map(|&(b, t)| (t, b))
            };
            let far = |block: u64| {
                video && below(block).is_some_and(|at| byte.saturating_sub(at.1) > CAPTION_BYTES)
            };
            while let Some(Reverse((block, start, end))) = up.peek()
                && (*start < reach || *end <= time || below(*block).is_none() || far(*block))
            {
                up.pop();
            }
            text[i] = up.peek().and_then(|Reverse((block, _, _))| below(*block));
        }
        keys.iter()
            .zip(text)
            .map(|(&(time, byte), text)| {
                let mut earliest = (time, byte);
                let near = |at: &(u64, u64)| !video || byte.saturating_sub(at.1) <= PRE_ROLL_BYTES;
                for (own, lead) in &audio {
                    let list = if own.is_empty() { &keys[..] } else { &own[..] };
                    if let Some(at) = floor(list, time.saturating_sub(*lead)).filter(near) {
                        earliest = earliest.min(at);
                    }
                }
                if let Some(at) = text {
                    earliest = earliest.min(at);
                }
                if uncued {
                    let reach = time.saturating_sub(CAPTION_REACH);
                    let from = keys.partition_point(|k| k.0 <= reach).saturating_sub(1);
                    let within = |k: &&(u64, u64)| {
                        k.0 <= time && (!video || byte.saturating_sub(k.1) <= CAPTION_BYTES)
                    };
                    if let Some(at) = keys[from..].iter().take_while(|k| k.0 <= time).find(within) {
                        earliest = earliest.min(*at);
                    }
                }
                let (restart_ns, restart) = restart_of(earliest, time, byte);
                IndexEntry { time_ns: time, byte, restart, restart_ns }
            })
            .collect()
    }

    #[test]
    fn audio_alone_is_its_own_index_and_restarts_its_pre_roll_ahead() {
        let tracks = vec![track(2, "A_OPUS")];
        let cues: Vec<Cue> = (0..4).map(|n| cue(2, n * S, 100 + n * 100, None)).collect();
        assert_eq!(key_track(&Cues::of(&cues), &tracks, &|_| true), Some(2));
        let entries = cue_entries(&cues, &tracks, &|_| true, 1_000_000);
        assert_eq!(restarts(&entries), [(100, 0), (100, 0), (200, 10), (300, 20)]);
    }

    #[test]
    fn a_grown_index_takes_the_first_keyframe_of_each_cluster_once() {
        let mut g = Grown { key: Some(1), ..Grown::default() };
        g.cluster(100);
        assert!(!g.block(2, 0, true), "another track");
        assert!(g.block(1, 0, true));
        assert!(!g.block(1, 40, true), "the second keyframe of the Cluster");
        g.cluster(900);
        assert!(!g.block(1, 80, false), "no keyframe yet");
        assert!(g.block(1, 120, true));
        g.cluster(100);
        assert!(!g.block(1, 0, true));
        assert_eq!(g.entries, [IndexEntry::key(0, 100), IndexEntry::key(120, 900)]);
        g.cluster(5_000);
        g.block(1, 4_000, true);
        g.cluster(2_000);
        g.block(1, 1_000, true);
        let times: Vec<u64> = g.entries.iter().map(|e| e.time_ns).collect();
        assert_eq!(times, [0, 120, 1_000, 4_000]);
        assert!(g.unpublished());
    }

    #[test]
    fn a_grown_index_is_due_at_its_first_key_and_then_at_growing_steps() {
        let mut g = Grown { key: Some(1), ..Grown::default() };
        let (mut due, mut copied) = (Vec::new(), 0);
        for n in 0..10_000u64 {
            g.cluster(n * 10);
            if g.block(1, n, true) {
                due.push(n + 1);
                copied += g.publish().0.len();
            }
        }
        assert_eq!(due[..10], [1, 2, 4, 8, 16, 32, 64, 128, 192, 288]);
        assert!(copied < 3 * 10_000, "{copied} entries copied");
        assert!(!g.block(1, 10_000, false) && g.unpublished());
    }

    /// Reads the keyframe at `secs` heading its Cluster, at a thousand bytes a second.
    fn key(g: &mut Grown, secs: u64) {
        g.cluster(secs * 1_000);
        g.block(1, secs * S, true);
    }

    fn unread(g: &Grown) -> Vec<u64> {
        g.unread.iter().map(|t| t / S).collect()
    }

    #[test]
    fn a_grown_index_keeps_the_stretches_its_jumps_left_unread() {
        let mut g = Grown { key: Some(1), ..Grown::default() };
        [0, 2, 4].into_iter().for_each(|s| key(&mut g, s));
        assert_eq!(unread(&g), [] as [u64; 0], "read from the start");
        g.jump(false);
        [20, 22].into_iter().for_each(|s| key(&mut g, s));
        assert_eq!(unread(&g), [20], "4 s to 20 s");
        g.jump(false);
        [10, 12].into_iter().for_each(|s| key(&mut g, s));
        assert_eq!(unread(&g), [10, 20], "a landing inside it splits it");
        let _ = g.publish();
        assert!(!g.unpublished());
        [14, 16, 18, 20].into_iter().for_each(|s| key(&mut g, s));
        assert_eq!(unread(&g), [10], "read on into 20 s");
        let (entries, published) = g.publish();
        assert_eq!((entries.len(), published), (10, vec![10 * S]));
        g.jump(false);
        key(&mut g, 20);
        assert!(!g.unpublished(), "a keyframe read again changes nothing");
        g.jump(true);
        key(&mut g, 0);
        assert_eq!(unread(&g), [10], "the start read again");
    }

    #[test]
    fn a_keyframe_left_out_or_dropped_leaves_the_stretch_over_it_unread() {
        let mut g = Grown { key: Some(1), ..Grown::default() };
        [0, 2, 4].into_iter().for_each(|s| key(&mut g, s));
        g.jump(false);
        [10, 12].into_iter().for_each(|s| key(&mut g, s));
        assert_eq!(unread(&g), [10]);
        g.jump(false);
        key(&mut g, 1);
        assert_eq!(unread(&g), [10], "inside a stretch read whole");
        assert!(g.drop_near(|t| t == 10 * S));
        assert_eq!(unread(&g), [12], "4 s to 12 s");
        assert!(g.drop_near(|t| t == 2 * S) && !g.drop_near(|t| t == 3 * S));
        assert_eq!(unread(&g), [12]);
        g.jump(false);
        key(&mut g, 12);
        g.cluster(5_000);
        assert!(!g.block(1, 14 * S, true), "out of order with the bytes");
        key(&mut g, 16);
        assert_eq!(unread(&g), [12, 16], "nothing joins the read past it");
    }

    #[test]
    fn a_grown_index_aims_back_by_the_widest_gap_read_side_by_side() {
        let mut g = Grown { key: Some(1), ..Grown::default() };
        key(&mut g, 0);
        assert_eq!(g.back(), BACK_UNKNOWN, "one keyframe");
        g.jump(false);
        key(&mut g, 3);
        assert_eq!(g.back(), BACK_UNKNOWN, "not side by side");
        key(&mut g, 7);
        assert_eq!(g.back(), 5 * S, "4 s and a second");
        key(&mut g, 40);
        assert_eq!(g.back(), 5 * S, "far apart, a stretch not read");
        key(&mut g, 52);
        assert_eq!(g.back(), BACK_MAX);
        assert!(g.keyed(7_000) && !g.keyed(7_001));
    }

    /// A restart reads aside the captions stored before its byte that still show, one up at
    /// the point by its duration or its track's next cue, and one stored ahead of its time.
    /// A track with a cue that places no block is not read aside at all.
    #[test]
    fn the_captions_up_at_a_restart_are_the_ones_stored_before_it_still_to_show() {
        let cue = |track: u64, s: u64, dur: Option<u64>, byte: u64, rel: Option<u64>| Cue {
            time_ns: s * S,
            track,
            byte,
            duration_ns: dur.map(|d| d * S),
            relative: rel,
        };
        let tracks = [track(1, "V_VP9"), track(3, "S_TEXT/UTF8"), track(4, "S_HDMV/PGS")];
        let cues = [
            cue(1, 0, None, 100, None),
            cue(3, 2, Some(3), 100, Some(10)),
            cue(4, 3, None, 100, Some(20)),
            cue(3, 6, Some(30), 100, Some(30)),
            cue(4, 9, None, 100, Some(40)),
            cue(1, 10, None, 200, None),
            cue(4, 12, None, 100, Some(50)),
            cue(3, 13, Some(1), 200, Some(10)),
        ];
        let packed = Cues::of(&cues);
        assert_eq!(placed(&packed, &tracks), [3, 4]);
        let ends = cue_ends(&packed, &tracks);
        let up = |on: &dyn Fn(u64) -> bool, byte: u64, at: u64| -> Vec<(u64, u64)> {
            let refs = up_at(&packed, &tracks, &ends, on, byte, at * S);
            refs.iter().map(|r| (r.track, r.time_ns / S)).collect()
        };
        let both = |_: u64| true;
        // the text of 2 s ended, the one of 6 s lasts, the bitmap of 9 s is up until 12 s and
        // may build on that of 3 s, and the one of 12 s was stored ahead
        assert_eq!(up(&both, 200, 11), [(4, 3), (3, 6), (4, 9), (4, 12)]);
        assert_eq!(up(&both, 200, 12), [(4, 3), (3, 6), (4, 9), (4, 12)]);
        assert_eq!(up(&|t| t == 4, 200, 30), [(4, 12)], "within the reach");
        assert_eq!(up(&|t| t == 3, 200, 11), [(3, 6)], "the linked track alone");
        assert_eq!(up(&both, 100, 11), [], "nothing lies before the first Cluster");
        assert_eq!(up(&both, 300, 40), [], "the last bitmap is past its reach");
        let mut unplaced = cues;
        unplaced[3].relative = None;
        assert_eq!(placed(&Cues::of(&unplaced), &tracks), [4]);
    }

    /// Every block of the last eight sets, each with a cue for each of its three.
    #[test]
    fn a_restart_reads_aside_every_block_of_the_sets_a_set_builds_on() {
        let tracks = [track(1, "V_VP9"), track(4, "S_HDMV/PGS")];
        let cues: Vec<Cue> = (0..60)
            .map(|n| Cue { relative: Some(n % 3), ..cue(4, n / 3 * S, 100, None) })
            .collect();
        let packed = Cues::of(&cues);
        let ends = cue_ends(&packed, &tracks);
        for (at, sets) in [(12, 5..13), (3, 0..4)] {
            let refs = up_at(&packed, &tracks, &ends, &|_| true, 200, at * S);
            let read: Vec<_> = refs.iter().map(|r| (r.time_ns / S, r.relative)).collect();
            let blocks = |set| (0..3).map(move |part| (set, part));
            let want: Vec<_> = sets.chain(at + 1..20).flat_map(blocks).collect();
            assert_eq!(read, want, "{at} s, those stored ahead too");
        }
    }

    /// A caption stored before the first keyframe has no key below it and must not shadow
    /// another active caption in the heap.
    #[test]
    fn a_caption_before_the_first_key_does_not_hide_another_caption() {
        let reach = CAPTION_REACH;
        let cues = Cues::of(&[
            Cue { time_ns: 0, track: 1, byte: 100, duration_ns: None, relative: None },
            Cue { time_ns: reach / 2, track: 1, byte: 200, duration_ns: None, relative: None },
        ]);
        let spans: [CaptionSpan; 2] = [(2, 0, reach, 50), (3, 0, reach, 150)];
        let left_out: [u64; 0] = [];

        let entries = cue_entries_of(
            &cues,
            &[],
            (&spans, &left_out),
            Some(1),
            &|_| true,
            (1_000_000, u64::MAX),
        );
        let second =
            entries.iter().find(|entry| entry.time_ns == reach / 2).expect("second video cue");
        assert_eq!((second.restart_ns, second.restart), (0, 100));
    }
}
