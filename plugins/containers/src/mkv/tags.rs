//! `Tags` and `Attachments` (RFC 9559 sections 5.1.7, 5.1.8) parsed from a borrowed byte window,
//! with the front `SeekHead` locating masters written after the Clusters. Allocates nothing.

use profluens_core::event::{TagAt, TagSink};

use crate::mkv::ebml::{self, id};
use crate::mkv::reader::{MAX_TRACKS, Track, parse_info, read_uint};
use crate::mkv::top::Heads;

/// `SimpleTag` nesting is unbounded (section 5.1.8.1.2), the cap bounds a crafted chain.
pub const MAX_NEST: usize = 6;

/// Levels >= this (TRACK, section 5.1.8.1.1.1) describe the file or its tracks, below them a part.
pub const TARGET_TRACK: u64 = 30;

pub const TARGET_DEFAULT: u64 = 50;

const MAX_KEY: usize = 64;

/// The bytes of `Tag`s read again for the further tracks they name, a `Tag` past that is not. A
/// crafted `Tags` names many tracks in a large one.
const MAX_AGAIN: usize = 1 << 20;

/// Absolute offsets of each master's ID octet, as far as a prefix reveals them.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SegmentIndex {
    pub segment_data_start: u64,
    pub info: Option<u64>,
    pub tracks: Option<u64>,
    pub tags: Option<u64>,
    pub attachments: Option<u64>,
    pub chapters: Option<u64>,
}

impl SegmentIndex {
    pub fn lowest(&self) -> Option<u64> {
        [self.info, self.tracks, self.tags, self.attachments].into_iter().flatten().min()
    }
}

/// Where the Segment's metadata masters are in a `prefix` starting at byte 0. Elements in the
/// window win over `SeekHead` claims, the one the window cuts too, and the first two `SeekHead`s
/// in the window are read. One a `SeekHead` points to past the window is for [`index_second`].
pub fn index_segment(prefix: &[u8]) -> Option<SegmentIndex> {
    let mut heads = Heads::new(prefix);
    let segment_data_start = heads.find(|head| head.id == id::SEGMENT)?.data_start as u64;
    let mut index = SegmentIndex { segment_data_start, ..SegmentIndex::default() };
    let mut seek_heads = 0usize;
    for head in heads {
        let at = Some(head.at as u64);
        match head.id {
            i if i == id::INFO => index.info = at,
            i if i == id::TRACKS => index.tracks = at,
            i if i == id::TAGS => index.tags = at,
            i if i == id::ATTACHMENTS => index.attachments = at,
            i if i == id::CHAPTERS => index.chapters = at,
            i if i == id::SEEK_HEAD && seek_heads < 2 => {
                seek_heads += 1;
                index_seek_head(head.body.unwrap_or_default(), segment_data_start, &mut index);
            }
            _ => {}
        }
    }
    Some(index)
}

/// The body of the second `SeekHead`, read whole past the head as the first of `behind`.
pub(crate) fn second_seek_head(behind: &[u8]) -> Option<&[u8]> {
    next_child(behind, 0).filter(|(h, _, _)| h.id == id::SEEK_HEAD).map(|(_, body, _)| body)
}

/// Adds to `index` what the `SeekHead` at the start of `behind` names and the head does not. The
/// first one must name the second (RFC 9559 section 6.3), mkvpropedit has it name nothing else
/// when the head has no room for more.
pub fn index_second(behind: &[u8], index: &mut SegmentIndex) {
    if let Some(body) = second_seek_head(behind) {
        index_seek_head(body, index.segment_data_start, index);
    }
}

fn index_seek_head(data: &[u8], segment_data_start: u64, index: &mut SegmentIndex) {
    for_each_child(data, |h, seek| {
        if h.id == id::SEEK
            && let Some((target, pos)) = seek_entry(seek)
        {
            let abs = segment_data_start.saturating_add(pos);
            match target {
                t if t == id::INFO => index.info.get_or_insert(abs),
                t if t == id::TRACKS => index.tracks.get_or_insert(abs),
                t if t == id::TAGS => index.tags.get_or_insert(abs),
                t if t == id::ATTACHMENTS => index.attachments.get_or_insert(abs),
                t if t == id::CHAPTERS => index.chapters.get_or_insert(abs),
                _ => &mut 0,
            };
        }
    });
}

fn seek_entry(data: &[u8]) -> Option<(&[u8], u64)> {
    let mut at = 0;
    let mut target = None;
    let mut pos = None;
    while let Some((id, body)) = ebml::child(data, &mut at, ebml::UNSAID).ok()? {
        if id == id::SEEK_ID {
            target = Some(body);
        } else if id == id::SEEK_POSITION {
            pos = Some(read_uint(body));
        }
    }
    Some((target?, pos?))
}

/// What a window holds of the element whose header begins at `window[0]`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Extent {
    Complete { len: usize },
    Short { total: u64 },
    Invalid,
}

/// An unknown-size master (RFC 8794 section 6.2) is [`Extent::Invalid`], it has no length to read.
pub fn element_extent(window: &[u8]) -> Extent {
    let Ok(h) = ebml::read_element_header(window, 0) else {
        return Extent::Invalid;
    };
    let Ok(Some(end)) = h.data_end() else {
        return Extent::Invalid;
    };
    if end <= window.len() {
        Extent::Complete { len: end }
    } else {
        Extent::Short { total: end as u64 }
    }
}

/// The `Info` duration in ns (RFC 9559 section 5.1.2), `info` including its header.
pub fn info_duration_ns(info: &[u8]) -> Option<u64> {
    let h = ebml::read_element_header(info, 0).ok()?;
    if h.id != id::INFO {
        return None;
    }
    let end = h.data_end().ok()??;
    let body = info.get(h.data_start..end.min(info.len()))?;
    let (scale, ticks) = parse_info(body).ok()?;
    let scale = scale.unwrap_or(crate::mkv::writer::DEFAULT_TIMESTAMP_SCALE);
    let ticks = ticks?;
    let ns = ticks * scale as f64;
    (ns.is_finite() && ns >= 0.0 && ns < u64::MAX as f64).then(|| ns.round() as u64)
}

/// `(sample_rate, channels)` of the first audio track. Zero means not stated.
pub fn audio_format(tracks: &[u8]) -> Option<(u32, u32)> {
    let body = master_body(tracks, id::TRACKS)?;
    let mut found = None;
    for_each_child(body, |h, entry| {
        if h.id != id::TRACK_ENTRY || found.is_some() {
            return;
        }
        let mut is_audio = false;
        let mut rate = 0u32;
        let mut channels = 0u32;
        for_each_child(entry, |c, cbody| match c.id {
            i if i == id::TRACK_TYPE => is_audio = read_uint(cbody) == 2,
            i if i == id::AUDIO => {
                for_each_child(cbody, |a, abody| match a.id {
                    j if j == id::SAMPLING_FREQUENCY => {
                        let hz = match abody.len() {
                            4 => f32::from_bits(u32::from_be_bytes(
                                abody.try_into().unwrap_or_default(),
                            )) as f64,
                            8 => f64::from_bits(u64::from_be_bytes(
                                abody.try_into().unwrap_or_default(),
                            )),
                            _ => 0.0,
                        };
                        if hz.is_finite() && hz > 0.0 && hz < u32::MAX as f64 {
                            rate = hz as u32;
                        }
                    }
                    j if j == id::CHANNELS => {
                        channels = read_uint(abody).min(u32::MAX as u64) as u32
                    }
                    _ => {}
                });
            }
            _ => {}
        });
        if is_audio {
            found = Some((rate, channels));
        }
    });
    found
}

/// The tracks `tracks`, a `Tracks` element, holds.
pub fn track_count(tracks: &[u8]) -> usize {
    let mut count = 0;
    if let Some(body) = master_body(tracks, id::TRACKS) {
        for_each_child(body, |h, _| count += usize::from(h.id == id::TRACK_ENTRY));
    }
    count
}

/// Parse a `Tags` element (RFC 9559 section 5.1.8) into `sink`. A `Tag` aimed below track level
/// or at a chapter, edition or attachment is left out.
/// At album level `TITLE` and `ARTIST` become `ALBUM` and `ALBUMARTIST`, only when some `Tag`
/// declares a level below 50, since a lone untargeted block defaults to 50 but means the recording.
/// Nested `SimpleTag`s are flattened, parent first, under their own names. Each comes with the
/// first TrackUID, the TargetTypeValue, the nesting and the language it has. Behind all of them
/// those of several tracks come again for each further one, marked [`TagAt::again`].
pub fn parse_tags(tags: &[u8], sink: &mut impl TagSink) {
    let Some(body) = master_body(tags, id::TAGS) else {
        return;
    };
    let album_scope = has_track_level(body);
    let mut several = false;
    for_each_child(body, |h, tag| {
        if h.id == id::TAG {
            let target = target_of(tag);
            several |= target.several;
            parse_tag(tag, target, album_scope, false, sink);
        }
    });
    if several {
        parse_again(body, album_scope, sink);
    }
}

/// The tags of several tracks once more for each but the first.
fn parse_again(body: &[u8], album_scope: bool, sink: &mut impl TagSink) {
    let mut left = MAX_AGAIN;
    for_each_child(body, |h, tag| {
        if h.id != id::TAG {
            return;
        }
        let target = target_of(tag);
        if !target.several {
            return;
        }
        let (uids, count) = track_uids(tag);
        for (at, &uid) in uids[..count].iter().enumerate().skip(1) {
            if uids[..at].contains(&uid) {
                continue;
            }
            let Some(rest) = left.checked_sub(tag.len()) else { return };
            left = rest;
            let target = Target { track: Some(uid), ..target };
            parse_tag(tag, target, album_scope, true, sink);
        }
    });
}

/// The first TagTrackUIDs of `tag` and how many, as many as a file has tracks.
fn track_uids(tag: &[u8]) -> ([u64; MAX_TRACKS], usize) {
    let (mut uids, mut count) = ([0; MAX_TRACKS], 0);
    for_each_child(tag, |h, targets| {
        if h.id != id::TARGETS {
            return;
        }
        for_each_child(targets, |c, body| {
            if c.id == id::TAG_TRACK_UID && count < MAX_TRACKS {
                uids[count] = read_uint(body);
                count += 1;
            }
        });
    });
    (uids, count)
}

/// Sets each track's `bitrate` from the `BPS` statistics tag of a `Tags` element that names it
/// by its TrackUID, as mkvmerge writes them. A tag of no track is left out.
pub fn bitrates(tags: &[u8], tracks: &mut [Track]) {
    if let Some(body) = master_body(tags, id::TAGS) {
        bitrates_in(body, tracks);
    }
}

/// [`bitrates`] over the `Tags` element's data.
pub(crate) fn bitrates_in(body: &[u8], tracks: &mut [Track]) {
    track_stat(body, b"BPS", bps, |uid, bps| {
        for track in tracks.iter_mut().filter(|track| track.uid == uid) {
            track.bitrate = bps;
        }
    });
}

/// The bits a second the `BPS` statistics tag of the track whose TrackUID is `uid` states in a
/// `Tags` element, the last such tag as [`bitrates`] takes it.
pub fn bitrate_of(tags: &[u8], uid: u64) -> Option<u64> {
    stat_of(tags, uid, b"BPS", bps)
}

/// The nanoseconds the `DURATION` statistics tag of the track whose TrackUID is `uid` states in
/// a `Tags` element, as mkvmerge and ffmpeg write it, the last such tag.
pub fn duration_of(tags: &[u8], uid: u64) -> Option<u64> {
    stat_of(tags, uid, b"DURATION", duration_ns)
}

fn stat_of(tags: &[u8], uid: u64, name: &[u8], read: fn(&str) -> Option<u64>) -> Option<u64> {
    let body = master_body(tags, id::TAGS)?;
    let mut out = None;
    track_stat(body, name, read, |of, v| {
        if of == uid {
            out = Some(v);
        }
    });
    out
}

/// Each statistics tag `name` of the Tags data `body`, as `read` takes its value, with every
/// TrackUID it targets.
fn track_stat(
    body: &[u8],
    name: &[u8],
    read: fn(&str) -> Option<u64>,
    mut each: impl FnMut(u64, u64),
) {
    for_each_child(body, |h, tag| {
        if h.id != id::TAG {
            return;
        }
        let mut stat = None;
        for_each_child(tag, |c, simple| {
            if c.id == id::SIMPLE_TAG {
                stat = stat.or_else(|| stat_value(simple, name, read));
            }
        });
        let Some(v) = stat else { return };
        for_each_child(tag, |c, targets| {
            if c.id != id::TARGETS {
                return;
            }
            for_each_child(targets, |t, uid| {
                let uid = read_uint(uid);
                if t.id == id::TAG_TRACK_UID && uid != 0 {
                    each(uid, v);
                }
            });
        });
    });
}

/// The value of a SimpleTag named `name`, `name-eng` as some tools name it, as `read` takes it.
fn stat_value(simple: &[u8], name: &[u8], read: fn(&str) -> Option<u64>) -> Option<u64> {
    let (mut named, mut value) = (&[][..], &[][..]);
    for_each_child(simple, |h, body| match h.id {
        i if i == id::TAG_NAME => named = ebml::read_string(body),
        i if i == id::TAG_STRING => value = ebml::read_string(body),
        _ => {}
    });
    let ours = named.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest[0] == b'-');
    core::str::from_utf8(value).ok().filter(|_| ours).and_then(read)
}

fn bps(v: &str) -> Option<u64> {
    v.trim().parse::<u64>().ok().filter(|&v| v > 0)
}

/// `HH:MM:SS.nnnnnnnnn` in nanoseconds, the fraction up to nine digits.
fn duration_ns(v: &str) -> Option<u64> {
    let mut it = v.trim().splitn(3, ':');
    let (h, m, s) = (it.next()?, it.next()?, it.next()?);
    let (s, frac) = s.split_once('.').unwrap_or((s, ""));
    let num = |d: &str| {
        (!d.is_empty() && d.len() <= 9 && d.bytes().all(|b| b.is_ascii_digit()))
            .then(|| d.parse::<u64>().ok())
            .flatten()
    };
    let frac = match frac {
        "" => 0,
        f => num(f)? * 10u64.pow(9 - f.len() as u32),
    };
    let secs =
        num(h)?.checked_mul(3600)?.checked_add(num(m)?.checked_mul(60)?)?.checked_add(num(s)?)?;
    secs.checked_mul(1_000_000_000)?.checked_add(frac)
}

fn has_track_level(body: &[u8]) -> bool {
    let mut found = false;
    for_each_child(body, |h, tag| {
        if h.id == id::TAG && target_of(tag).level < TARGET_DEFAULT {
            found = true;
        }
    });
    found
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Target {
    level: u64,
    pinned: bool,
    /// The first TagTrackUID, 0 for all of the file, which one of 0 among them says too.
    track: Option<u64>,
    /// More than one track is named and none is 0.
    several: bool,
}

impl Default for Target {
    fn default() -> Self {
        Self { level: TARGET_DEFAULT, pinned: false, track: None, several: false }
    }
}

/// A level below [`TARGET_TRACK`] or a chapter, edition or attachment UID fails it.
/// `TagTrackUID` does not, a scanner wants a track's tags.
pub(crate) fn emits_for_file(level: u64, pinned: bool) -> bool {
    level >= TARGET_TRACK && !pinned
}

fn target_of(tag: &[u8]) -> Target {
    let mut target = Target::default();
    for_each_child(tag, |h, targets| {
        if h.id != id::TARGETS {
            return;
        }
        for_each_child(targets, |c, body| match c.id {
            // empty is the default (RFC 8794 section 6.1), 0 is out of range
            i if i == id::TARGET_TYPE_VALUE => {
                target.level = Some(read_uint(body)).filter(|&v| v > 0).unwrap_or(TARGET_DEFAULT)
            }
            i if i == id::TAG_TRACK_UID => {
                let uid = read_uint(body);
                target.several = uid != 0
                    && (target.several || target.track.is_some_and(|had| had != 0 && had != uid));
                target.track = target.track.filter(|_| uid != 0).or(Some(uid));
            }
            i if i == id::TAG_CHAPTER_UID
                || i == id::TAG_EDITION_UID
                || i == id::TAG_ATTACHMENT_UID =>
            {
                target.pinned |= read_uint(body) != 0;
            }
            _ => {}
        });
    });
    target
}

fn parse_tag(tag: &[u8], target: Target, album_scope: bool, again: bool, sink: &mut impl TagSink) {
    if !emits_for_file(target.level, target.pinned) {
        return;
    }
    let album = album_scope && target.level >= TARGET_DEFAULT;
    let level = u8::try_from(target.level).unwrap_or(u8::MAX);
    let at = TagAt { track: target.track.unwrap_or(0), level, again, ..TagAt::default() };
    for_each_child(tag, |h, simple| {
        if h.id == id::SIMPLE_TAG {
            emit_simple_tag(simple, album, at, sink);
        }
    });
}

/// A SimpleTag and the ones nested in it, depth first, at most [`MAX_NEST`] deep.
fn emit_simple_tag(simple: &[u8], album: bool, at: TagAt<'_>, sink: &mut impl TagSink) {
    emit_one(simple, album, at, sink);
    // per open SimpleTag, its body and where its next child starts
    let mut open = [(&[][..], 0usize); MAX_NEST];
    open[0] = (simple, 0);
    let mut n = 1;
    while n > 0 {
        let (body, from) = open[n - 1];
        let Some((h, nested, next)) = next_child(body, from) else {
            n -= 1;
            continue;
        };
        open[n - 1].1 = next;
        if h.id == id::SIMPLE_TAG && n < MAX_NEST {
            emit_one(nested, album, TagAt { depth: n as u8, ..at }, sink);
            open[n] = (nested, 0);
            n += 1;
        }
    }
}

/// One without a name or a value goes out too, what is nested in it may have both.
fn emit_one(simple: &[u8], album: bool, at: TagAt<'_>, sink: &mut impl TagSink) {
    let text = |body| core::str::from_utf8(ebml::read_string(body)).unwrap_or_default();
    let (mut name, mut value, mut language, mut bcp47) = ("", "", "", "");
    for_each_child(simple, |h, body| match h.id {
        i if i == id::TAG_NAME => name = text(body),
        i if i == id::TAG_STRING => value = text(body),
        i if i == id::TAG_LANGUAGE => language = text(body),
        i if i == id::TAG_LANGUAGE_BCP47 => bcp47 = text(body),
        _ => {}
    });
    // the BCP 47 one overrides the other, whose default is und
    let language = if bcp47.is_empty() { language } else { bcp47 };
    let language = if language.eq_ignore_ascii_case("und") { "" } else { language };
    let mut buf = [0u8; MAX_KEY];
    // what is nested describes its parent, it is no title or part of the file
    let key = match at.depth {
        0 => canonical_key(name, album, &mut buf),
        _ => uppercased(name, &mut buf),
    };
    sink.text_at(TagAt { language, ..at }, key, value);
}

fn canonical_key<'a>(name: &'a str, album: bool, buf: &'a mut [u8; MAX_KEY]) -> &'a str {
    match uppercased(name, buf) {
        "TITLE" if album => "ALBUM",
        "ARTIST" if album => "ALBUMARTIST",
        "PART_NUMBER" => {
            if album {
                "DISCNUMBER"
            } else {
                "TRACKNUMBER"
            }
        }
        "TOTAL_PARTS" => {
            if album {
                "DISCTOTAL"
            } else {
                "TRACKTOTAL"
            }
        }
        "DATE_RELEASED" | "DATE_RECORDED" | "DATE_WRITTEN" | "DATE_DIGITIZED" => "DATE",
        key => key,
    }
}

/// `name` with its ASCII letters uppercased in `buf`, as it is when longer than that.
fn uppercased<'a>(name: &'a str, buf: &'a mut [u8; MAX_KEY]) -> &'a str {
    if name.len() > MAX_KEY || !name.bytes().any(|b| b.is_ascii_lowercase()) {
        return name; // already canonical, the common path, borrowed
    }
    for (dst, src) in buf.iter_mut().zip(name.bytes()) {
        *dst = src.to_ascii_uppercase();
    }
    core::str::from_utf8(&buf[..name.len()]).unwrap_or(name)
}

/// Parse `Attachments` (RFC 9559 section 5.1.7), emitting `image/*` files as pictures, `cover.*`
/// ones first.
pub fn parse_attachments(attachments: &[u8], sink: &mut impl TagSink) {
    let Some(body) = master_body(attachments, id::ATTACHMENTS) else {
        return;
    };
    for cover_pass in [true, false] {
        for_each_child(body, |h, file| {
            if h.id == id::ATTACHED_FILE {
                emit_attachment(file, cover_pass, sink);
            }
        });
    }
}

fn emit_attachment(file: &[u8], cover_pass: bool, sink: &mut impl TagSink) {
    let mut name: &str = "";
    let mut mime: Option<&str> = None;
    let mut data: Option<&[u8]> = None;
    for_each_child(file, |h, body| match h.id {
        i if i == id::FILE_NAME => {
            name = core::str::from_utf8(ebml::read_string(body)).unwrap_or("")
        }
        i if i == id::FILE_MEDIA_TYPE => mime = core::str::from_utf8(ebml::read_string(body)).ok(),
        i if i == id::FILE_DATA => data = Some(body),
        _ => {}
    });

    let (Some(mime), Some(data)) = (mime, data) else {
        return;
    };
    // Compared case-insensitively without a folded copy, which would allocate.
    if strip_prefix_ascii_ci(mime, "image/").is_none() || data.is_empty() {
        return;
    }
    if is_cover_name(name) == cover_pass {
        sink.picture(mime, data);
    }
}

/// A cover's file name by the Matroska attachment convention, `cover`, `small_cover`,
/// `cover_land` and `cover_port`, any extension and case.
pub(crate) fn is_cover_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let stem = strip_suffix_ascii_ci(stem, "_land")
        .or_else(|| strip_suffix_ascii_ci(stem, "_port"))
        .unwrap_or(stem);
    let stem = strip_prefix_ascii_ci(stem, "small_").unwrap_or(stem);
    stem.eq_ignore_ascii_case("cover")
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let at = s.len().checked_sub(suffix.len())?;
    let tail = s.get(at..)?;
    tail.eq_ignore_ascii_case(suffix).then(|| &s[..at])
}

pub(crate) fn master_body<'a>(data: &'a [u8], want: &[u8]) -> Option<&'a [u8]> {
    let h = ebml::read_element_header(data, 0).ok()?;
    if h.id != want {
        return None;
    }
    let end = match h.data_end() {
        Ok(Some(end)) => end.min(data.len()),
        _ => data.len(),
    };
    data.get(h.data_start..end)
}

/// A child that cannot be read stops the walk, so corruption costs only what follows it.
pub(crate) fn for_each_child<'a>(
    body: &'a [u8],
    mut f: impl FnMut(&ebml::ElementHeader<'a>, &'a [u8]),
) {
    let mut at = 0usize;
    while let Some((h, data, end)) = next_child(body, at) {
        f(&h, data);
        at = end;
    }
}

/// The child of `body` starting at byte `at`, its header, its body and where the next starts.
pub(crate) fn next_child<'a>(
    body: &'a [u8],
    at: usize,
) -> Option<(ebml::ElementHeader<'a>, &'a [u8], usize)> {
    if at >= body.len() {
        return None;
    }
    let h = ebml::read_element_header(body, at).ok()?;
    let end = h.data_end().ok()??;
    if end > body.len() || end <= at {
        return None;
    }
    Some((h, body.get(h.data_start..end)?, end))
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn master(element_id: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = children.concat();
        let mut out = Vec::new();
        ebml::write_id(&mut out, element_id);
        ebml::write_size(&mut out, body.len() as u64);
        out.extend_from_slice(&body);
        out
    }

    fn uint(element_id: &[u8], v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        ebml::write_uint(&mut out, element_id, v);
        out
    }

    fn utf8(element_id: &[u8], v: &str) -> Vec<u8> {
        let mut out = Vec::new();
        ebml::write_string(&mut out, element_id, v);
        out
    }

    fn binary(element_id: &[u8], v: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        ebml::write_binary(&mut out, element_id, v);
        out
    }

    fn simple_tag(name: &str, value: &str, nested: &[Vec<u8>]) -> Vec<u8> {
        let mut kids = vec![utf8(id::TAG_NAME, name), utf8(id::TAG_STRING, value)];
        kids.extend_from_slice(nested);
        master(id::SIMPLE_TAG, &kids)
    }

    fn targets(level: Option<u64>, track_uid: Option<u64>, chapter_uid: Option<u64>) -> Vec<u8> {
        let mut kids = Vec::new();
        if let Some(l) = level {
            kids.push(uint(id::TARGET_TYPE_VALUE, l));
        }
        if let Some(t) = track_uid {
            kids.push(uint(id::TAG_TRACK_UID, t));
        }
        if let Some(c) = chapter_uid {
            kids.push(uint(id::TAG_CHAPTER_UID, c));
        }
        master(id::TARGETS, &kids)
    }

    fn tag(targets: Vec<u8>, simples: &[Vec<u8>]) -> Vec<u8> {
        let mut kids = vec![targets];
        kids.extend_from_slice(simples);
        master(id::TAG, &kids)
    }

    fn tags_element(tags: &[Vec<u8>]) -> Vec<u8> {
        master(id::TAGS, tags)
    }

    #[test]
    fn a_duration_tag_reads_to_the_nanosecond() {
        assert_eq!(duration_ns("00:04:22.800000000"), Some(262_800_000_000));
        assert_eq!(duration_ns("01:00:00"), Some(3_600_000_000_000));
        assert_eq!(duration_ns("00:00:10.5"), Some(10_500_000_000));
        for bad in ["", "10.5", "00:00:1x", "00:00:01.1234567890", "-1:00:00"] {
            assert_eq!(duration_ns(bad), None, "{bad:?}");
        }
    }

    /// The statistics mkvmerge and ffmpeg write each track, ffmpeg names them `DURATION-eng`.
    #[test]
    fn a_tracks_duration_is_its_statistics_tag() {
        let tags = tags_element(&[
            tag(targets(None, Some(7), None), &[simple_tag("DURATION", "00:00:10.000000000", &[])]),
            tag(targets(None, Some(9), None), &[simple_tag("DURATION-eng", "00:01:00", &[])]),
            tag(targets(None, Some(11), None), &[simple_tag("DURATIONS", "00:01:00", &[])]),
        ]);
        assert_eq!(duration_of(&tags, 7), Some(10_000_000_000));
        assert_eq!(duration_of(&tags, 9), Some(60_000_000_000));
        assert_eq!(duration_of(&tags, 11), None, "another name");
        assert_eq!(duration_of(&tags, 8), None, "no tag of it");
    }

    fn attached_file(name: &str, mime: &str, data: &[u8]) -> Vec<u8> {
        master(
            id::ATTACHED_FILE,
            &[
                utf8(id::FILE_NAME, name),
                utf8(id::FILE_MEDIA_TYPE, mime),
                binary(id::FILE_DATA, data),
                uint(id::FILE_UID, 0x1234),
            ],
        )
    }

    fn info(scale: u64, duration_ticks: f64) -> Vec<u8> {
        let mut dur = Vec::new();
        ebml::write_f64(&mut dur, id::DURATION, duration_ticks);
        master(id::INFO, &[uint(id::TIMESTAMP_SCALE, scale), dur])
    }

    fn seek_head(entries: &[(&[u8], u64)]) -> Vec<u8> {
        let seeks: Vec<Vec<u8>> = entries
            .iter()
            .map(|(target, pos)| {
                master(id::SEEK, &[binary(id::SEEK_ID, target), uint(id::SEEK_POSITION, *pos)])
            })
            .collect();
        master(id::SEEK_HEAD, &seeks)
    }

    fn ebml_header() -> Vec<u8> {
        master(id::EBML, &[utf8(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)])
    }

    fn segment_file(level1: &[Vec<u8>]) -> (Vec<u8>, u64) {
        let header = ebml_header();
        let body: Vec<u8> = level1.concat();
        let mut seg = Vec::new();
        ebml::write_id(&mut seg, id::SEGMENT);
        ebml::write_size(&mut seg, body.len() as u64);
        let data_start = (header.len() + seg.len()) as u64;
        let mut out = header;
        out.extend_from_slice(&seg);
        out.extend_from_slice(&body);
        (out, data_start)
    }

    fn tracks(rate: f64, channels: u64) -> Vec<u8> {
        let mut freq = Vec::new();
        ebml::write_f64(&mut freq, id::SAMPLING_FREQUENCY, rate);
        let audio = master(id::AUDIO, &[freq, uint(id::CHANNELS, channels)]);
        let entry =
            master(id::TRACK_ENTRY, &[uint(id::TRACK_NUMBER, 1), uint(id::TRACK_TYPE, 2), audio]);
        master(id::TRACKS, &[entry])
    }

    fn cluster(n: usize) -> Vec<u8> {
        master(id::CLUSTER, &[binary(id::SIMPLE_BLOCK, &vec![0u8; n])])
    }

    #[derive(Default)]
    struct Collect {
        text: Vec<(String, String)>,
        pictures: Vec<(String, usize)>,
    }

    impl Collect {
        fn get(&self, key: &str) -> Option<&str> {
            self.text.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
        }
        fn keys(&self) -> Vec<&str> {
            self.text.iter().map(|(k, _)| k.as_str()).collect()
        }
    }

    impl TagSink for Collect {
        fn text(&mut self, key: &str, value: &str) {
            self.text.push((key.to_string(), value.to_string()));
        }
        fn picture(&mut self, mime: &str, data: &[u8]) {
            self.pictures.push((mime.to_string(), data.len()));
        }
    }

    fn parse(tags: &[u8]) -> Collect {
        let mut c = Collect::default();
        parse_tags(tags, &mut c);
        c
    }

    #[test]
    fn a_flat_tag_block_maps_onto_canonical_keys() {
        let t = tags_element(&[tag(
            targets(None, None, None),
            &[
                simple_tag("TITLE", "Enough", &[]),
                simple_tag("ARTIST", "Fred again..", &[]),
                simple_tag("ALBUM", "Actual Life 3", &[]),
                simple_tag("DATE_RELEASED", "2022-10-28", &[]),
                simple_tag("PART_NUMBER", "7", &[]),
                simple_tag("TOTAL_PARTS", "12", &[]),
                simple_tag("GENRE", "Électronique", &[]),
            ],
        )]);
        let c = parse(&t);
        assert_eq!(c.get("TITLE"), Some("Enough"));
        assert_eq!(c.get("ARTIST"), Some("Fred again.."));
        assert_eq!(c.get("ALBUM"), Some("Actual Life 3"));
        assert_eq!(c.get("DATE"), Some("2022-10-28"), "DATE_RELEASED is the file's DATE");
        assert_eq!(c.get("TRACKNUMBER"), Some("7"), "PART_NUMBER at track scope");
        assert_eq!(c.get("TRACKTOTAL"), Some("12"));
        assert_eq!(c.get("GENRE"), Some("Électronique"), "non-ASCII UTF-8 passes through");
    }

    #[test]
    fn null_terminated_tag_strings_read_as_their_value() {
        let padded = master(
            id::SIMPLE_TAG,
            &[binary(id::TAG_NAME, b"TITLE\0"), binary(id::TAG_STRING, b"Enough\0\0")],
        );
        let t = tags_element(&[tag(targets(None, None, None), &[padded])]);
        let c = parse(&t);
        assert_eq!(c.get("TITLE"), Some("Enough"));
    }

    #[test]
    fn unknown_names_pass_through_uppercased() {
        let t = tags_element(&[tag(
            targets(None, None, None),
            &[
                simple_tag("ENCODER", "Lavf60.3.100", &[]),
                simple_tag("mood", "restless", &[]),
                simple_tag("Replaygain_Track_Gain", "-7.35 dB", &[]),
            ],
        )]);
        let c = parse(&t);
        assert_eq!(c.get("ENCODER"), Some("Lavf60.3.100"));
        assert_eq!(c.get("MOOD"), Some("restless"));
        assert_eq!(c.get("REPLAYGAIN_TRACK_GAIN"), Some("-7.35 dB"));
    }

    #[test]
    fn an_overlong_name_is_not_truncated() {
        let long = "x".repeat(MAX_KEY + 10);
        let t = tags_element(&[tag(targets(None, None, None), &[simple_tag(&long, "v", &[])])]);
        let c = parse(&t);
        assert_eq!(c.keys(), vec![long.as_str()], "passed through unfolded, not cut short");
    }

    #[test]
    fn a_lone_default_level_block_is_the_tracks_own() {
        let t = tags_element(&[tag(
            targets(None, None, None),
            &[simple_tag("TITLE", "Song", &[]), simple_tag("ARTIST", "Band", &[])],
        )]);
        let c = parse(&t);
        assert_eq!(c.get("TITLE"), Some("Song"));
        assert_eq!(c.get("ARTIST"), Some("Band"));
        assert_eq!(c.get("ALBUM"), None);
        assert_eq!(c.get("ALBUMARTIST"), None);
    }

    #[test]
    fn album_level_remaps_when_a_track_level_exists() {
        let t = tags_element(&[
            tag(
                targets(Some(50), None, None),
                &[
                    simple_tag("TITLE", "Actual Life 3", &[]),
                    simple_tag("ARTIST", "Fred again..", &[]),
                    simple_tag("PART_NUMBER", "2", &[]),
                    simple_tag("TOTAL_PARTS", "3", &[]),
                ],
            ),
            tag(
                targets(Some(30), None, None),
                &[
                    simple_tag("TITLE", "Enough", &[]),
                    simple_tag("ARTIST", "Fred again..", &[]),
                    simple_tag("PART_NUMBER", "7", &[]),
                ],
            ),
        ]);
        let c = parse(&t);
        assert_eq!(c.get("ALBUM"), Some("Actual Life 3"));
        assert_eq!(c.get("ALBUMARTIST"), Some("Fred again.."));
        assert_eq!(c.get("DISCNUMBER"), Some("2"), "PART_NUMBER at album level is the disc");
        assert_eq!(c.get("DISCTOTAL"), Some("3"));
        assert_eq!(c.get("TITLE"), Some("Enough"), "the track block keeps TITLE");
        assert_eq!(c.get("ARTIST"), Some("Fred again.."));
        assert_eq!(c.get("TRACKNUMBER"), Some("7"));
    }

    #[test]
    fn sub_track_and_chapter_scoped_tags_are_skipped() {
        let t = tags_element(&[
            tag(targets(Some(30), None, None), &[simple_tag("TITLE", "The recording", &[])]),
            tag(targets(Some(20), None, None), &[simple_tag("TITLE", "Movement II", &[])]),
            tag(targets(Some(10), None, None), &[simple_tag("TITLE", "A shot", &[])]),
            tag(targets(Some(30), None, Some(99)), &[simple_tag("TITLE", "Chapter 4", &[])]),
        ]);
        let c = parse(&t);
        assert_eq!(c.get("TITLE"), Some("The recording"));
        assert_eq!(c.keys().len(), 1, "only the unscoped track-level tag survives");
    }

    #[test]
    fn a_track_scoped_tag_is_kept() {
        let t = tags_element(&[
            tag(targets(None, None, None), &[simple_tag("ENCODER", "Lavf60.3.100", &[])]),
            tag(
                targets(None, Some(0x9A7B_C3D2), None),
                &[simple_tag("DURATION", "00:59:37.640000000", &[])],
            ),
        ]);
        let c = parse(&t);
        assert_eq!(c.get("ENCODER"), Some("Lavf60.3.100"));
        assert_eq!(c.get("DURATION"), Some("00:59:37.640000000"));
    }

    #[test]
    fn nested_simple_tags_are_flattened_parent_first() {
        let t = tags_element(&[tag(
            targets(None, None, None),
            &[simple_tag(
                "ARTIST",
                "The Beatles",
                &[
                    simple_tag("SORT_WITH", "Beatles, The", &[]),
                    simple_tag("INSTRUMENTS", "guitar", &[]),
                ],
            )],
        )]);
        let c = parse(&t);
        assert_eq!(
            c.keys(),
            vec!["ARTIST", "SORT_WITH", "INSTRUMENTS"],
            "parent precedes children"
        );
        assert_eq!(c.get("ARTIST"), Some("The Beatles"));
        assert_eq!(c.get("SORT_WITH"), Some("Beatles, The"));
    }

    /// At album level too, it is the title and the part of what it is nested in.
    #[test]
    fn a_nested_tag_keeps_its_own_name() {
        let inner = ["title", "ARTIST", "PART_NUMBER", "TOTAL_PARTS", "DATE_RELEASED"]
            .map(|name| simple_tag(name, "x", &[]));
        let t = tags_element(&[
            tag(targets(Some(50), None, None), &[simple_tag("ORIGINAL", "film", &inner)]),
            tag(targets(Some(30), None, None), &[simple_tag("PART_NUMBER", "7", &inner[2..3])]),
        ]);
        let want = ["ORIGINAL", "TITLE", "ARTIST", "PART_NUMBER", "TOTAL_PARTS", "DATE_RELEASED"];
        assert_eq!(parse(&t).keys(), [&want[..], &["TRACKNUMBER", "PART_NUMBER"]].concat());
    }

    /// The BCP 47 language over the older one, and "und" is none.
    #[test]
    fn a_tag_comes_with_its_language_and_its_target() {
        #[derive(Default)]
        struct Told(Vec<(u64, u8, u8, String)>);
        impl TagSink for Told {
            fn text(&mut self, _key: &str, _value: &str) {}
            fn text_at(&mut self, at: TagAt<'_>, _key: &str, _value: &str) {
                self.0.push((at.track, at.level, at.depth, at.language.to_string()));
            }
            fn picture(&mut self, _mime: &str, _data: &[u8]) {}
        }
        let old = |code: &str| utf8(id::TAG_LANGUAGE, code);
        let new = utf8(id::TAG_LANGUAGE_BCP47, "pt-BR");
        let nested = simple_tag("SORT", "x", &[new.clone(), old("por")]);
        let t = tags_element(&[
            tag(
                targets(Some(30), Some(9), None),
                &[simple_tag("TITLE", "x", &[old("ger"), nested])],
            ),
            tag(targets(None, None, None), &[simple_tag("TITLE", "x", &[old("und")])]),
            tag(targets(Some(1 << 40), None, None), &[simple_tag("TITLE", "x", &[old("UND")])]),
        ]);
        let mut told = Told::default();
        parse_tags(&t, &mut told);
        let want = [(9, 30, 0, "ger"), (9, 30, 1, "pt-BR"), (0, 50, 0, ""), (0, 255, 0, "")];
        assert_eq!(told.0, want.map(|(track, level, depth, of)| (track, level, depth, of.into())));
    }

    /// A TagTrackUID of 0 is every track (RFC 9559 section 5.1.8.1.1.3), wherever it stands.
    #[test]
    fn a_track_uid_of_0_among_others_is_the_whole_file() {
        for (uids, want) in
            [(&[][..], 0), (&[0], 0), (&[5], 5), (&[5, 6], 5), (&[0, 5], 0), (&[5, 0], 0)]
        {
            let uids: Vec<_> = uids.iter().map(|&uid| uint(id::TAG_TRACK_UID, uid)).collect();
            let tag = master(id::TAG, &[master(id::TARGETS, &uids)]);
            let body = master_body(&tag, id::TAG).unwrap();
            assert_eq!(target_of(body).track.unwrap_or(0), want, "{uids:?}");
        }
    }

    /// The UID, whether it is a repeat, the depth and the key.
    type Tagged = (u64, bool, u8, String);

    /// The tags with what they are about, and the keys a sink that keeps none of that gets.
    fn told(tags: &[u8]) -> (Vec<Tagged>, Vec<String>) {
        #[derive(Default)]
        struct Told(Vec<Tagged>);
        impl TagSink for Told {
            fn text(&mut self, _key: &str, _value: &str) {}
            fn text_at(&mut self, at: TagAt<'_>, key: &str, _value: &str) {
                self.0.push((at.track, at.again, at.depth, key.to_string()));
            }
            fn picture(&mut self, _mime: &str, _data: &[u8]) {}
        }
        let mut told = Told::default();
        parse_tags(tags, &mut told);
        (told.0, parse(tags).keys().into_iter().map(str::to_string).collect())
    }

    fn aimed(uids: impl IntoIterator<Item = u64>, simples: &[Vec<u8>]) -> Vec<u8> {
        let uids: Vec<_> = uids.into_iter().map(|uid| uint(id::TAG_TRACK_UID, uid)).collect();
        tag(master(id::TARGETS, &uids), simples)
    }

    #[test]
    fn a_tag_of_several_tracks_comes_again_for_each_behind_the_others() {
        let title = [simple_tag("TITLE", "x", &[simple_tag("SORT", "y", &[])])];
        let genre = [simple_tag("GENRE", "z", &[])];
        let (all, plain) =
            told(&tags_element(&[aimed([5, 6, 5, 7, 6], &title), aimed([], &genre)]));
        let tag = |uid, again, depth, key: &str| (uid, again, depth, key.to_string());
        let mut want = vec![tag(5, false, 0, "TITLE"), tag(5, false, 1, "SORT")];
        want.push(tag(0, false, 0, "GENRE"));
        for uid in [6, 7] {
            want.extend([tag(uid, true, 0, "TITLE"), tag(uid, true, 1, "SORT")]);
        }
        assert_eq!(all, want);
        assert_eq!(plain, ["TITLE", "SORT", "GENRE"], "once for one that keeps no track");
        for uids in [&[5, 0, 6][..], &[0, 5, 6], &[5, 6, 0], &[5, 5]] {
            let (all, _) = told(&tags_element(&[aimed(uids.iter().copied(), &genre)]));
            assert_eq!(all.len(), 1, "{uids:?}");
        }
    }

    #[test]
    fn a_crafted_tag_of_many_tracks_is_repeated_up_to_a_cap() {
        let genre = simple_tag("GENRE", "z", &[]);
        let repeats = |tags: &[Vec<u8>]| {
            told(&tags_element(tags)).0.iter().filter(|(_, again, ..)| *again).count()
        };
        assert_eq!(repeats(&[aimed(1..=400, std::slice::from_ref(&genre))]), MAX_TRACKS - 1);
        let large = aimed(1..=200, &vec![genre.clone(); 1_000]);
        let body = master_body(&large, id::TAG).unwrap().len();
        let times = MAX_AGAIN / body;
        assert!((2..199).contains(&times), "{times}");
        assert_eq!(repeats(&[large.clone(), large]), times * 1_000);
        let small = aimed([1, 2], std::slice::from_ref(&genre));
        let huge = aimed([1, 2], &vec![genre; MAX_AGAIN / 8]);
        assert_eq!(repeats(&[huge, small]), 1, "one too large leaves the room to the next");
    }

    #[test]
    fn nesting_is_depth_capped() {
        let mut inner = simple_tag("LEVEL", "deepest", &[]);
        for i in 0..MAX_NEST + 8 {
            inner = simple_tag("LEVEL", &format!("{i}"), &[inner]);
        }
        let t = tags_element(&[tag(targets(None, None, None), &[inner])]);
        let c = parse(&t);
        assert_eq!(c.keys().len(), MAX_NEST, "exactly the cap, and no recursion past it");
    }

    #[test]
    fn incomplete_or_non_utf8_pairs_emit_nothing() {
        let name_only = master(id::SIMPLE_TAG, &[utf8(id::TAG_NAME, "TITLE")]);
        let value_only = master(id::SIMPLE_TAG, &[utf8(id::TAG_STRING, "orphan")]);
        let empty_value = simple_tag("TITLE", "", &[]);
        let bad_utf8 = master(
            id::SIMPLE_TAG,
            &[utf8(id::TAG_NAME, "TITLE"), binary(id::TAG_STRING, &[0xFF, 0xFE])],
        );
        let t = tags_element(&[tag(
            targets(None, None, None),
            &[name_only, value_only, empty_value, bad_utf8, simple_tag("ARTIST", "real", &[])],
        )]);
        let c = parse(&t);
        assert_eq!(c.keys(), vec!["ARTIST"], "only the well-formed pair is emitted");
    }

    #[test]
    fn degenerate_tags_elements_emit_nothing() {
        assert!(parse(&tags_element(&[])).text.is_empty());
        assert!(parse(&tags_element(&[tag(targets(None, None, None), &[])])).text.is_empty());
        assert!(parse(&info(1_000_000, 5.0)).text.is_empty(), "wrong element ID");
        assert!(parse(&[]).text.is_empty());
        assert!(parse(&[0xFF, 0xFF, 0xFF]).text.is_empty());
    }

    fn attach(files: &[Vec<u8>]) -> Collect {
        let mut c = Collect::default();
        parse_attachments(&master(id::ATTACHMENTS, files), &mut c);
        c
    }

    #[test]
    fn attachments_emit_images_cover_first() {
        let c = attach(&[
            attached_file("banner.png", "image/png", &[1u8; 40]),
            attached_file("subtitles.srt", "text/plain", &[2u8; 10]),
            attached_file("cover.jpg", "image/jpeg", &[3u8; 100]),
            attached_file("DejaVuSans.ttf", "application/x-truetype-font", &[4u8; 20]),
        ]);
        assert_eq!(
            c.pictures,
            vec![("image/jpeg".to_string(), 100), ("image/png".to_string(), 40)],
            "cover.jpg first, then the other image; the font and the subtitles are not pictures"
        );
    }

    #[test]
    fn the_cover_naming_convention_is_matched_loosely() {
        for name in
            ["cover.jpg", "Cover.PNG", "small_cover.jpg", "cover_land.jpg", "COVER_PORT.png"]
        {
            assert!(is_cover_name(name), "{name} is a cover");
        }
        for name in ["banner.png", "coverart.jpg", "folder.jpg", "", "recover.png"] {
            assert!(!is_cover_name(name), "{name} is not");
        }
    }

    #[test]
    fn only_image_attachments_with_data_become_pictures() {
        let no_mime = master(id::ATTACHED_FILE, &[utf8(id::FILE_NAME, "cover.jpg")]);
        let no_data = master(
            id::ATTACHED_FILE,
            &[utf8(id::FILE_NAME, "cover.jpg"), utf8(id::FILE_MEDIA_TYPE, "image/jpeg")],
        );
        let empty = attached_file("cover.jpg", "image/jpeg", &[]);
        let c =
            attach(&[no_mime, no_data, empty, attached_file("a.webp", "IMAGE/WebP", &[9u8; 7])]);
        assert_eq!(c.pictures, vec![("IMAGE/WebP".to_string(), 7)]);
    }

    #[test]
    fn audio_format_reads_the_first_audio_track() {
        assert_eq!(audio_format(&tracks(48_000.0, 2)), Some((48_000, 2)));

        let video = master(id::TRACK_ENTRY, &[uint(id::TRACK_NUMBER, 1), uint(id::TRACK_TYPE, 1)]);
        let mut freq = Vec::new();
        ebml::write_f32(&mut freq, id::SAMPLING_FREQUENCY, 44_100.0);
        let audio_entry = master(
            id::TRACK_ENTRY,
            &[
                uint(id::TRACK_NUMBER, 2),
                uint(id::TRACK_TYPE, 2),
                master(id::AUDIO, &[freq, uint(id::CHANNELS, 6)]),
            ],
        );
        assert_eq!(
            audio_format(&master(id::TRACKS, &[video, audio_entry])),
            Some((44_100, 6)),
            "a 4-octet float reads too, and the video track is stepped over"
        );
    }

    #[test]
    fn audio_format_declines_what_it_cannot_read() {
        let video_only = master(id::TRACKS, &[master(id::TRACK_ENTRY, &[uint(id::TRACK_TYPE, 1)])]);
        assert_eq!(audio_format(&video_only), None);
        assert_eq!(audio_format(&master(id::TRACKS, &[])), None);
        assert_eq!(audio_format(&tags_element(&[])), None, "wrong element ID");
        assert_eq!(audio_format(&[]), None);

        for bad in [-48_000.0f64, f64::NAN, f64::INFINITY] {
            assert_eq!(audio_format(&tracks(bad, 2)), Some((0, 2)), "{bad} is not a rate");
        }
        let odd_width = master(
            id::TRACKS,
            &[master(
                id::TRACK_ENTRY,
                &[
                    uint(id::TRACK_TYPE, 2),
                    master(id::AUDIO, &[binary(id::SAMPLING_FREQUENCY, &[1, 2, 3])]),
                ],
            )],
        );
        assert_eq!(audio_format(&odd_width), Some((0, 0)));
    }

    #[test]
    fn index_segment_finds_the_masters_in_the_window() {
        let level1 = [
            seek_head(&[(id::INFO, 0), (id::TAGS, 0)]), // positions deliberately wrong
            info(1_000_000, 3_000.0),
            tracks(48_000.0, 2),
            tags_element(&[tag(targets(None, None, None), &[simple_tag("TITLE", "T", &[])])]),
            cluster(64),
        ];
        let (file, data_start) = segment_file(&level1);
        let ix = index_segment(&file).expect("a Segment");
        assert_eq!(ix.segment_data_start, data_start);

        let info_at = ix.info.expect("Info") as usize;
        let tags_at = ix.tags.expect("Tags") as usize;
        assert_eq!(&file[info_at..info_at + id::INFO.len()], id::INFO, "points at the Info header");
        assert_eq!(&file[tags_at..tags_at + id::TAGS.len()], id::TAGS);
        assert_eq!(ix.attachments, None, "the file has none");
        let tracks_at = ix.tracks.expect("Tracks") as usize;
        assert_eq!(audio_format(&file[tracks_at..]), Some((48_000, 2)));
        assert_eq!(info_duration_ns(&file[info_at..]), Some(3_000_000_000));
        assert_eq!(parse(&file[tags_at..]).get("TITLE"), Some("T"));
    }

    #[test]
    fn index_segment_reaches_trailing_masters_through_the_seek_head() {
        let filler = 200_000;
        let tags =
            tags_element(&[tag(targets(None, None, None), &[simple_tag("TITLE", "Far", &[])])]);
        let attachments =
            master(id::ATTACHMENTS, &[attached_file("cover.jpg", "image/jpeg", &[7u8; 5_000])]);

        // The SeekHead length depends on the positions it carries, so iterate to the fixed point.
        let (mut tags_pos, mut att_pos) = (0u64, 0u64);
        for _ in 0..8 {
            let head = [
                seek_head(&[(id::TAGS, tags_pos), (id::ATTACHMENTS, att_pos)]),
                info(1_000_000, 1.0),
                cluster(filler),
            ]
            .concat();
            tags_pos = head.len() as u64;
            att_pos = tags_pos + tags.len() as u64;
        }

        let level1 = [
            seek_head(&[(id::TAGS, tags_pos), (id::ATTACHMENTS, att_pos)]),
            info(1_000_000, 1.0),
            cluster(filler),
            tags.clone(),
            attachments.clone(),
        ];
        let (file, data_start) = segment_file(&level1);

        let prefix = &file[..64 * 1024];
        let ix = index_segment(prefix).expect("a Segment");
        assert_eq!(ix.segment_data_start, data_start);
        let tags_at = ix.tags.expect("Tags via the SeekHead") as usize;
        let att_at = ix.attachments.expect("Attachments via the SeekHead") as usize;
        assert!(tags_at > prefix.len(), "the tags really are past the prefix");
        assert_eq!(&file[tags_at..tags_at + tags.len()], &tags[..], "the position is exact");
        assert_eq!(&file[att_at..att_at + attachments.len()], &attachments[..]);

        assert_eq!(
            element_extent(&file[tags_at..tags_at + 8]),
            Extent::Short { total: tags.len() as u64 }
        );
        assert_eq!(element_extent(&file[tags_at..]), Extent::Complete { len: tags.len() });
        assert_eq!(parse(&file[tags_at..tags_at + tags.len()]).get("TITLE"), Some("Far"));

        let mut c = Collect::default();
        parse_attachments(&file[att_at..att_at + attachments.len()], &mut c);
        assert_eq!(c.pictures, vec![("image/jpeg".to_string(), 5_000)]);
    }

    #[test]
    fn info_duration_applies_the_timestamp_scale() {
        assert_eq!(info_duration_ns(&info(1_000_000, 3_000.0)), Some(3_000_000_000));
        assert_eq!(info_duration_ns(&info(100_000, 30_000.0)), Some(3_000_000_000));
        assert_eq!(info_duration_ns(&info(1_000_000, 1_234.5)), Some(1_234_500_000));
        assert_eq!(
            info_duration_ns(&master(id::INFO, &[uint(id::TIMESTAMP_SCALE, 1_000_000)])),
            None
        );
        assert_eq!(info_duration_ns(&tags_element(&[])), None);
        assert_eq!(info_duration_ns(&[]), None);
    }

    #[test]
    fn a_corrupt_duration_is_rejected() {
        for bad in [-1.0f64, f64::INFINITY, f64::NAN, f64::MAX] {
            assert_eq!(info_duration_ns(&info(1_000_000, bad)), None, "{bad} is not a duration");
        }
    }

    #[test]
    fn element_extent_measures_or_asks_for_more() {
        let t = tags_element(&[tag(targets(None, None, None), &[simple_tag("A", "b", &[])])]);
        assert_eq!(element_extent(&t), Extent::Complete { len: t.len() });
        let mut padded = t.clone();
        padded.extend_from_slice(&[0u8; 100]);
        assert_eq!(element_extent(&padded), Extent::Complete { len: t.len() });
        assert_eq!(element_extent(&t[..6]), Extent::Short { total: t.len() as u64 });
        assert_eq!(element_extent(&[]), Extent::Invalid);
        assert_eq!(element_extent(&[0x00, 0x01]), Extent::Invalid, "a VINT wider than 8 octets");

        let mut unknown = Vec::new();
        ebml::write_id(&mut unknown, id::SEGMENT);
        ebml::write_unknown_size(&mut unknown);
        assert_eq!(element_extent(&unknown), Extent::Invalid, "no declared end to read to");
    }

    #[test]
    fn index_segment_declines_what_is_not_a_segment() {
        assert_eq!(index_segment(&[]), None);
        assert_eq!(index_segment(b"ID3\x04\x00\x00\x00\x00\x00\x00"), None);
        let (file, _) = segment_file(&[info(1_000_000, 1.0)]);
        assert_eq!(index_segment(&file[..6]), None);
    }

    #[test]
    fn a_self_referential_seek_head_terminates() {
        let level1 = [seek_head(&[(id::SEEK_HEAD, 0), (id::TAGS, u64::MAX)]), info(1_000_000, 1.0)];
        let (file, _) = segment_file(&level1);
        let ix = index_segment(&file).expect("a Segment");
        assert_eq!(ix.tags, Some(u64::MAX));
        assert!(ix.info.is_some());
    }

    #[test]
    fn truncation_never_panics() {
        let level1 = [
            seek_head(&[(id::INFO, 0), (id::TAGS, 40), (id::ATTACHMENTS, 90)]),
            info(1_000_000, 4_242.0),
            tags_element(&[
                tag(
                    targets(Some(50), Some(7), None),
                    &[simple_tag("TITLE", "Album", &[simple_tag("SORT_WITH", "s", &[])])],
                ),
                tag(targets(Some(30), None, None), &[simple_tag("PART_NUMBER", "3", &[])]),
            ]),
            master(id::ATTACHMENTS, &[attached_file("cover.jpg", "image/jpeg", &[0xAB; 300])]),
            cluster(32),
        ];
        let (file, _) = segment_file(&level1);
        for n in 0..file.len() {
            let w = &file[..n];
            let _ = index_segment(w);
            let _ = element_extent(w);
            let _ = info_duration_ns(w);
            let mut c = Collect::default();
            parse_tags(w, &mut c);
            parse_attachments(w, &mut c);
        }
    }

    #[test]
    fn hostile_structures_never_panic() {
        let mut c = Collect::default();
        let mut huge = Vec::new();
        ebml::write_id(&mut huge, id::TAGS);
        ebml::write_size(&mut huge, ebml::MAX_VINT_DATA);
        huge.extend_from_slice(&[0u8; 4]);
        parse_tags(&huge, &mut c);
        parse_attachments(&huge, &mut c);

        let mut inner = Vec::new();
        ebml::write_id(&mut inner, id::TAG);
        ebml::write_size(&mut inner, 10_000);
        let mut outer = Vec::new();
        ebml::write_id(&mut outer, id::TAGS);
        ebml::write_size(&mut outer, inner.len() as u64);
        outer.extend_from_slice(&inner);
        parse_tags(&outer, &mut c);

        for a in 0u8..=255 {
            parse_tags(&[a], &mut c);
            parse_attachments(&[a], &mut c);
            let _ = index_segment(&[a]);
            let _ = element_extent(&[a]);
            let _ = info_duration_ns(&[a]);
            for b in [0u8, 1, 0x7F, 0x80, 0xFF] {
                parse_tags(&[a, b], &mut c);
                let _ = element_extent(&[a, b]);
            }
        }
        assert!(c.text.is_empty() && c.pictures.is_empty(), "nothing valid was in any of that");
    }

    #[test]
    fn an_empty_or_zero_target_level_is_the_default() {
        for level in [binary(id::TARGET_TYPE_VALUE, b""), uint(id::TARGET_TYPE_VALUE, 0)] {
            let tag = tag(master(id::TARGETS, &[level]), &[]);
            let body = master_body(&tag, id::TAG).expect("a Tag");
            assert_eq!(target_of(body).level, TARGET_DEFAULT);
        }
    }

    #[test]
    fn a_name_in_lower_case_maps_as_its_upper_case_does() {
        for (name, album, key) in [
            ("part_number", false, "TRACKNUMBER"),
            ("Total_Parts", true, "DISCTOTAL"),
            ("title", true, "ALBUM"),
            ("artist", true, "ALBUMARTIST"),
            ("date_released", false, "DATE"),
            ("title", false, "TITLE"),
        ] {
            assert_eq!(canonical_key(name, album, &mut [0; MAX_KEY]), key, "{name}");
        }
    }

    #[test]
    fn a_master_the_window_cuts_is_indexed() {
        let head = [master(id::EBML, &[]), id::SEGMENT.to_vec(), vec![0xFF]].concat();
        let tags =
            tags_element(&[tag(targets(None, None, None), &[simple_tag("TITLE", "x", &[])])]);
        let file = [head.clone(), tags].concat();
        let index = index_segment(&file[..head.len() + 8]).expect("a Segment");
        assert_eq!(index.tags, Some(head.len() as u64));
    }
}
