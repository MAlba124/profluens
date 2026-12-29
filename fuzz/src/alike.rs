//! Any [`Plan`] plays a sound file as one linear push does. Without a seek each pad puts out
//! the same buffers. After one it puts out nothing the linear play does not, and what the
//! [`Hold`] of its format says it must.

// Test rig, not an element.
#![allow(clippy::disallowed_methods)]

use std::fmt;

use profluens_containers::mkv::MatroskaReader;
use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::reader::PTS_NONE;
use profluens_containers::mp4::{Mp4Reader, Track};
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::StreamKind;
use profluens_core::time::Timestamp;

use crate::mkv::GAP;
use crate::rig::{Broke, CONTROL, Plan, Played, Row, SeekKind, Target, run_rows};

/// What the last seek of a play is held to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Captions alone are read where an index says they lie and this one lies, some are left out
    /// with or without a seek.
    Misled,
    /// Nothing the linear play does not put out.
    Known,
    /// Each picture and sound pad plays on to its end from where it starts.
    Whole,
    /// That, and none stays empty with something to play from its presentation point on.
    Played,
    /// That from its presentation point on. Nothing shown or heard from there is left out, a
    /// picture starts at a keyframe at or before it, and the captions up there come too.
    Point,
}

/// How a format is played.
#[derive(Clone, Copy)]
pub struct Format {
    pub target: Target,
    /// Whether a file is one every plan must agree on.
    pub sound: fn(&[u8]) -> bool,
    /// Whether a play from elsewhere in the file is one from its start less what lies before.
    pub seekable: fn(&[u8]) -> bool,
    /// What a seek of the plan in the file is held to, given its linear play.
    pub hold: fn(&Plan, &[u8], &Played) -> Hold,
    /// Whether media is shown again, which a push cannot go back for. A pull is held to a pull.
    pub again: fn(&[u8]) -> bool,
}

pub const MKV: Format = Format {
    target: crate::mkv::TARGET,
    sound: sound_mkv,
    seekable,
    hold: crate::mkv::hold,
    again: |_| false,
};
pub const MP4: Format = Format {
    target: crate::mp4::TARGET,
    sound: sound_mp4,
    seekable: seekable_mp4,
    hold: |_, _, _| Hold::Known,
    again: |file| tracks_of(file).iter().any(|track| track.goes_back),
};

/// Sound beside a picture starts with the keyframe's Cluster, a muxer stores what is heard with
/// the keyframe at most this far before it (`PRE_ROLL_BYTES` in mkv/index.rs).
const INTERLEAVE: u64 = 1_000_000_000;
/// The tick a muxer stamps by.
const TICK: u64 = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unlike {
    Broke(Broke),
    /// Only one play failed.
    Failed {
        linear: bool,
        planned: bool,
    },
    Count {
        pad: usize,
        linear: usize,
        planned: usize,
    },
    /// Buffer `nth` of a pad differs without a seek.
    Row {
        pad: usize,
        nth: usize,
        linear: Row,
        planned: Row,
    },
    /// A buffer put out behind a seek that linear play has none of.
    Foreign(Row),
    /// Linear play puts out a buffer a seek leaves out.
    Lost {
        point: Timestamp,
        row: Row,
    },
    /// A picture pad starts behind a seek at a buffer that is no keyframe or late.
    Start {
        point: Timestamp,
        row: Row,
    },
}

impl fmt::Display for Unlike {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unlike::Broke(broke) => write!(f, "{broke}"),
            Unlike::Failed { linear, planned } => {
                write!(f, "linear play failed {linear}, the planned one {planned}")
            }
            Unlike::Count { pad, linear, planned } => {
                write!(f, "pad {pad} put out {linear} buffers linear, {planned} planned")
            }
            Unlike::Row { pad, nth, linear, planned } => {
                write!(f, "buffer {nth} of pad {pad} is {linear:?} linear, {planned:?} planned")
            }
            Unlike::Foreign(row) => write!(f, "linear play has no {row:?}"),
            Unlike::Lost { point, row } => write!(f, "a seek to {point:?} leaves out {row:?}"),
            Unlike::Start { point, row } => write!(f, "a seek to {point:?} starts at {row:?}"),
        }
    }
}

impl std::error::Error for Unlike {}

impl From<Broke> for Unlike {
    fn from(broke: Broke) -> Self {
        Unlike::Broke(broke)
    }
}

/// What a buffer is wherever its play started. Not its discontinuities, nor its dts, nor when
/// a codec head is sent, again behind each seek.
fn content(row: &Row) -> (usize, u64, bool, usize, u64) {
    let pts = if row.flags.contains(BufferFlags::HEADER) { 0 } else { row.pts.0 };
    (row.pad, pts, row.flags.contains(BufferFlags::KEYFRAME), row.len, row.hash)
}

/// The linear play every plan is held to, on the same pads and pools, a push but for a pull of
/// a file that shows media `again`.
fn linear(plan: &Plan, again: bool) -> Plan {
    Plan {
        pull: plan.pull && again,
        chunk_max: 1 << 20,
        delay_max: 0,
        seeks: [None, None],
        ..*plan
    }
}

pub fn check(plan: &Plan, file: &[u8], format: &Format) -> Result<(), Unlike> {
    let (ran, reference) = run_rows(&linear(plan, (format.again)(file)), file, &format.target)?;
    let (other, planned) = run_rows(plan, file, &format.target)?;
    if ran.failed != other.failed {
        return Err(Unlike::Failed { linear: ran.failed, planned: other.failed });
    }
    if ran.failed {
        return Ok(());
    }
    let hold = (format.hold)(plan, file, &reference);
    if !planned.flushes.is_empty() {
        // past the steps back the first picture is taken for a keyframe by the container's flag
        let first = |row: &Row| {
            let before = |other: &&Row| (other.pad, other.run) == (row.pad, row.run);
            let is_body = |other: &&Row| !other.flags.contains(BufferFlags::HEADER);
            let mut own = planned.rows.iter().filter(before).filter(is_body);
            hold != Hold::Point && own.next() == Some(row)
        };
        let mut known: Vec<_> = reference.rows.iter().map(content).collect();
        known.sort_unstable();
        let has = |row| known.binary_search(&row).is_ok();
        let mut foreign = planned.rows.iter().filter(|row| !has(content(row)));
        let taken = |row: &Row| {
            let (pad, pts, _, len, hash) = content(row);
            row.run > 0 && first(row) && has((pad, pts, false, len, hash))
        };
        if let Some(row) = foreign.find(|row| !taken(row)) {
            return Err(Unlike::Foreign(*row));
        }
    }
    if crate::rig::say() {
        eprintln!("profluens-fuzz {plan:?} hold {hold:?} flushes {:?}", planned.flushes);
    }
    if hold == Hold::Misled {
        return Ok(());
    }
    let of = |played: &Played, pad, run: Option<usize>| -> Vec<Row> {
        let row = |row: &&Row| row.pad == pad && run.is_none_or(|run| row.run == run);
        played.rows.iter().filter(row).copied().collect()
    };
    let video = reference.kinds.iter().zip(0..).any(|(kind, pad)| {
        *kind == StreamKind::Video && reference.rows.iter().any(|row| row.pad == pad)
    });
    for pad in 0..reference.kinds.len() {
        let flushes = planned.flushes.iter().filter(|flush| flush.0 == pad);
        let Some((_, point)) = flushes.clone().last() else {
            // a seek answered by a skip, or sent as the run ended
            same(pad, &of(&reference, pad, None), &of(&planned, pad, None))?;
            continue;
        };
        let (linear, tail) = (of(&reference, pad, None), of(&planned, pad, Some(flushes.count())));
        let point = point.unwrap_or(Timestamp::ZERO);
        held(hold, (reference.kinds[pad], video), point, &linear, &tail)?;
    }
    Ok(())
}

/// Two plays of a pad put out the same.
fn same(pad: usize, linear: &[Row], planned: &[Row]) -> Result<(), Unlike> {
    let differs = |(one, other): (&Row, &Row)| content(one) != content(other);
    if let Some(nth) = linear.iter().zip(planned).position(differs) {
        let (linear, planned) = (linear[nth], planned[nth]);
        return Err(Unlike::Row { pad, nth, linear, planned });
    }
    match (linear.len(), planned.len()) {
        (linear, planned) if linear != planned => Err(Unlike::Count { pad, linear, planned }),
        _ => Ok(()),
    }
}

/// What a pad put out behind its last flush, `tail`, against all of it. `video` when a picture
/// plays beside it.
fn held(
    hold: Hold,
    (kind, video): (StreamKind, bool),
    point: Timestamp,
    linear: &[Row],
    tail: &[Row],
) -> Result<(), Unlike> {
    let body = |rows: &[Row]| -> Vec<Row> {
        rows.iter().filter(|row| !row.flags.contains(BufferFlags::HEADER)).copied().collect()
    };
    let (linear, tail) = (body(linear), body(tail));
    let lost = |row: &Row| Err(Unlike::Lost { point, row: *row });
    let is_key = |row: &&Row| row.flags.contains(BufferFlags::KEYFRAME);
    if hold == Hold::Known {
        return Ok(());
    }
    if kind.sparse() {
        let up = |row: &&Row| {
            let ends = Some(row.duration).filter(|ns| ns.is_some());
            let ends = ends.map_or(row.pts, |ns| row.pts.saturating_add(ns));
            // the next block may start a tick ahead of where a duration rounds this one's end to
            let shown = row.pts < point && ends.0 > point.0.saturating_add(TICK);
            hold == Hold::Point && row.pts != Timestamp::NONE && (row.pts >= point || shown)
        };
        let mut left = tail.iter();
        let missed =
            linear.iter().filter(up).find(|row| !left.any(|other| content(other) == content(row)));
        return missed.map_or(Ok(()), lost);
    }
    // the last of the linear play, so the first that differs from the end back was left out
    let differs = |(one, other): (&Row, &Row)| content(one) != content(other);
    let whole = tail.get(usize::from(hold != Hold::Point)..).unwrap_or_default();
    if let Some(back) = linear.iter().rev().zip(whole.iter().rev()).position(differs) {
        return lost(&linear[linear.len() - 1 - back]);
    }
    if hold == Hold::Played && tail.is_empty() {
        // a search for a keyframe goes back no further than its bound
        let near = |row: &&Row| is_key(row) && row.pts.0.saturating_add(GAP) >= point.0;
        let on = |row: &&Row| row.pts != Timestamp::NONE && row.pts >= point;
        let opens = kind != StreamKind::Video || linear.iter().any(|row| near(&row));
        return linear.iter().find(|row| opens && on(row)).map_or(Ok(()), lost);
    }
    let Some(missed) = linear.len().checked_sub(tail.len()).map(|n| &linear[..n]) else {
        let (pad, linear, planned) = (tail[0].pad, linear.len(), tail.len());
        return Err(Unlike::Count { pad, linear, planned });
    };
    if hold != Hold::Point {
        return Ok(());
    }
    if kind == StreamKind::Video {
        let from = |row: &&Row| is_key(row) && row.pts <= point;
        return match (linear.iter().find(from), tail.first()) {
            (Some(row), None) => lost(row),
            (Some(_), Some(row)) if !is_key(&row) || row.pts > point => {
                Err(Unlike::Start { point, row: *row })
            }
            _ => Ok(()),
        };
    }
    let late = if video { INTERLEAVE } else { 0 };
    let after =
        |row: &&Row| row.pts != Timestamp::NONE && row.pts.0 >= point.0.saturating_add(late);
    missed.iter().find(after).map_or(Ok(()), lost)
}

/// Whether a picture or sound track of `reader` goes without a frame so long that a play ends its
/// pad (`OVER_NS` in mkv/element.rs), which one from elsewhere in the file may not.
fn silent(reader: &mut MatroskaReader) -> bool {
    const OVER: u64 = 30_000_000_000;
    let captions = reader.tracks().iter().filter(|track| track.codec_id.starts_with("S_"));
    let captions: Vec<u64> = captions.map(|track| track.track_number).collect();
    let mut last: Vec<(u64, u64)> = Vec::new();
    let (mut first, mut newest, mut over) = (None, 0, false);
    while let Some(frame) = reader.next_frame() {
        let (number, at) = (frame.track_number, frame.pts_ns);
        if at == PTS_NONE || captions.contains(&number) {
            continue;
        }
        newest = newest.max(at);
        // one that begins late stood at the first frame of any
        let begin = *first.get_or_insert(at);
        let stood = match last.iter_mut().find(|track| track.0 == number) {
            Some((_, last)) => std::mem::replace(last, at.max(*last)),
            None => {
                last.push((number, at));
                begin
            }
        };
        over |= newest.saturating_sub(stood) > OVER;
    }
    over
}

/// Whether every Tracks of `file` is the first one's, as of a file joined to itself or one encoded
/// alike.
fn one_tracks(file: &[u8]) -> bool {
    // a SeekHead names it too, behind the header of a SeekID
    let named = |at: usize| file[..at].ends_with(&[0x53, 0xAB, 0x84]);
    let ids = file.windows(4).enumerate().filter(|(_, window)| *window == id::TRACKS);
    let mut tracks = ids.filter(|(at, _)| !named(*at)).map(|(at, _)| {
        let end = ebml::read_element_header(file, at).ok()?.data_end().ok()??;
        file.get(at..end)
    });
    let first = tracks.next().flatten();
    first.is_some() && tracks.all(|other| other == first)
}

/// A Matroska file read to its end with no damage under one Tracks, stated once or alike. A pulled
/// walk and a pushed one may resume at other places behind damage, and a pulled one reads the
/// first Tracks alone. One that does not start with its EBML header (RFC 8794 section 11.1) is
/// refused by the opener, so no demuxer is built for it.
pub fn sound_mkv(file: &[u8]) -> bool {
    if !file.starts_with(id::EBML) {
        return false;
    }
    let mut reader = MatroskaReader::new();
    let read = reader.push(file).is_ok() && reader.finish().is_ok() && reader.tracks_ready();
    // a pull knows the Cues and ends such a pad sooner than a push does
    let silent = silent(&mut reader);
    read && !silent
        && !crate::mkv::timeless(file)
        && one_tracks(file)
        && reader.take_damage().is_none()
        && reader.take_undecoded().is_none()
}

/// A Matroska file whose every Cluster ID starts one and whose tracks run on to their ends.
fn seekable(file: &[u8]) -> bool {
    let mut reader = MatroskaReader::new();
    !crate::mkv::decoy(file) && reader.push(file).is_ok() && !silent(&mut reader)
}

/// Whether more fragments than state a time are in `file`. Only the durations place such a one, so
/// one an index places elsewhere is at two times at once.
fn untimed(file: &[u8], index: &[u8; 4]) -> bool {
    let count = |name: &[u8; 4]| file.windows(4).filter(|window| window == name).count();
    count(index) > 0 && count(b"traf") > count(b"tfdt")
}

/// Whether a top level box, the one a file ends in to its end, holds the name of a fragment.
fn buried(file: &[u8]) -> bool {
    let mut rest = file;
    while let Some((head, body)) = rest.split_first_chunk::<8>() {
        if *head == [0; 8] {
            // padding, up to the box whose size starts in it
            let next = rest.windows(8).position(|at| at[4..].iter().all(u8::is_ascii_alphanumeric));
            let Some(next) = next else { return false };
            rest = &rest[next..];
            continue;
        }
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let size = match (size, body.first_chunk::<8>()) {
            (1, Some(long)) => usize::try_from(u64::from_be_bytes(*long)).unwrap_or(usize::MAX),
            _ => size,
        };
        let size = if size < 8 { rest.len() } else { size.min(rest.len()) };
        if rest[8..size].windows(4).any(|name| name == b"moof") {
            return true;
        }
        rest = &rest[size..];
    }
    false
}

/// The tracks of the MP4 `file` as its head has them.
fn tracks_of(file: &[u8]) -> Vec<Track> {
    let reader = crate::mp4::head(file).and_then(|head| Mp4Reader::new(&head).ok());
    reader.map_or(Vec::new(), |reader| reader.tracks().to_vec())
}

/// An MP4 file a seek may land anywhere in, no fragment in another box and none of two times. A
/// picture without a time of its own takes one by those around it, which a seek need not read.
fn seekable_mp4(file: &[u8]) -> bool {
    !untimed(file, b"sidx")
        && !buried(file)
        && !tracks_of(file).iter().any(|track| track.decode_timed)
}

/// An MP4 file whose fragments, where it has any, read to the end.
pub fn sound_mp4(file: &[u8]) -> bool {
    if untimed(file, b"mfra") {
        return false;
    }
    let reader = crate::mp4::head(file).and_then(|head| Mp4Reader::new(&head).ok());
    let Some(mut reader) = reader else { return false };
    reader.push_bytes(file);
    while reader.next_sample().is_some() {}
    reader.take_error().is_none() && !reader.is_lost()
}

/// Input as [`crate::rig::fuzz`] takes it.
pub fn fuzz(input: &[u8], format: &Format) {
    let (control, file) = input.split_at(input.len().min(CONTROL));
    let mut plan = Plan::decode(control);
    // a byte seek names a time that is not its byte's, so what it stamps is the caller's
    for seek in &mut plan.seeks {
        *seek = seek.filter(|s| s.kind != SeekKind::Byte);
    }
    let seeks = plan.seeks.iter().any(|seek| seek.is_some());
    if !(format.sound)(file) || seeks && !(format.seekable)(file) {
        return;
    }
    match check(&plan, file, format) {
        // the bounds are the demuxer targets' to hold
        Ok(()) | Err(Unlike::Broke(Broke::Heap { .. } | Broke::Output { .. })) => {}
        Err(unlike) => panic!("{unlike}, {plan:?}, {} file bytes", file.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pts: u64, key: bool) -> Row {
        Row {
            pad: 0,
            run: 0,
            pts: Timestamp(pts),
            dts: Timestamp::NONE,
            duration: Timestamp::NONE,
            flags: if key { BufferFlags::KEYFRAME } else { BufferFlags::empty() },
            len: 1,
            hash: pts,
        }
    }

    #[test]
    fn a_pad_that_plays_nothing_with_something_left_is_told() {
        let second = 1_000_000_000;
        let linear: Vec<Row> = (0..90).map(|sec| row(sec * second, sec % 5 == 0)).collect();
        for kind in [StreamKind::Video, StreamKind::Audio] {
            let held = |hold, sec, tail: &[Row]| {
                held(hold, (kind, false), Timestamp(sec * second), &linear, tail)
            };
            assert_eq!(held(Hold::Whole, 48, &[]), Ok(()), "{kind:?}");
            assert!(matches!(held(Hold::Played, 48, &[]), Err(Unlike::Lost { .. })), "{kind:?}");
            assert_eq!(held(Hold::Played, 48, &linear[45..]), Ok(()), "{kind:?}");
            assert_eq!(held(Hold::Played, 95, &[]), Ok(()), "{kind:?} past the end");
        }
    }

    #[test]
    fn a_file_joined_to_one_encoded_alike_is_compared() {
        let tracks = |body: &[u8]| {
            let mut out = Vec::new();
            ebml::write_id(&mut out, id::TRACKS);
            ebml::write_size(&mut out, body.len() as u64);
            out.extend_from_slice(body);
            out
        };
        let (one, other) = (tracks(b"one"), tracks(b"two"));
        assert!(one_tracks(&one) && one_tracks(&one.repeat(2)));
        assert!(!one_tracks(&[one, other].concat()) && !one_tracks(b"none"));
    }

    #[test]
    fn a_fragment_behind_padding_is_not_in_another_box() {
        let boxed = |name: &[u8], body: &[u8]| {
            [&(body.len() as u32 + 8).to_be_bytes()[..], name, body].concat()
        };
        let fragment = boxed(b"moof", &[7; 20]);
        for pad in 8..13 {
            let file = [boxed(b"free", &[1; 9]), vec![0; pad], fragment.clone()].concat();
            assert!(!buried(&file), "{pad} zeroes");
        }
        assert!(buried(&boxed(b"mdat", &fragment)));
    }
}
