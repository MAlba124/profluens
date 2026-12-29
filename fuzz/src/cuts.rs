//! What a reader gives does not depend on how its file is cut into pushes.

// Test rig, not an element.
#![allow(clippy::disallowed_methods)]

use std::fmt;

use profluens_containers::mkv::{Frame, MatroskaReader, Track};
use profluens_containers::mp4::Mp4Reader;

pub const PIECES: [usize; 8] = [1, 3, 7, 64, 188, 1024, 4096, 65536];

/// The most of a file read, one octet a push over more is all driver.
const FILE_MAX: usize = 128 << 10;

/// Where two reads of a file part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Differs {
    /// Only one of them failed.
    Failed {
        whole: bool,
        cut: bool,
    },
    Tracks,
    Count {
        whole: usize,
        cut: usize,
    },
    /// The first frame or sample that is not the same.
    Nth(usize),
}

impl fmt::Display for Differs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Differs::Failed { whole, cut } => write!(f, "whole failed {whole}, cut failed {cut}"),
            Differs::Tracks => f.write_str("the tracks differ"),
            Differs::Count { whole, cut } => write!(f, "{whole} frames whole, {cut} cut"),
            Differs::Nth(nth) => write!(f, "frame {nth} differs"),
        }
    }
}

impl std::error::Error for Differs {}

/// The first that differs, else a count that does.
fn compare<T: PartialEq>(whole: &[T], cut: &[T]) -> Result<(), Differs> {
    match whole.iter().zip(cut).position(|(one, other)| one != other) {
        Some(nth) => Err(Differs::Nth(nth)),
        None if whole.len() != cut.len() => {
            Err(Differs::Count { whole: whole.len(), cut: cut.len() })
        }
        None => Ok(()),
    }
}

struct MkvRead {
    tracks: Vec<Track>,
    frames: Vec<Frame>,
    failed: bool,
}

fn read_mkv(file: &[u8], piece: usize) -> MkvRead {
    let mut reader = MatroskaReader::new();
    let (mut frames, mut failed) = (Vec::new(), false);
    for part in file.chunks(piece) {
        failed = reader.push(part).is_err();
        frames.extend(std::iter::from_fn(|| reader.next_frame()));
        if failed {
            break;
        }
    }
    if !failed {
        failed = reader.finish().is_err();
        frames.extend(std::iter::from_fn(|| reader.next_frame()));
    }
    let mut tracks = reader.tracks().to_vec();
    // Tags behind the head are read when a push holds them whole, probe reads them apart.
    tracks.iter_mut().for_each(|track| track.bitrate = 0);
    MkvRead { tracks, frames, failed }
}

pub fn mkv(file: &[u8], piece: usize) -> Result<(), Differs> {
    let file = &file[..file.len().min(FILE_MAX)];
    let (whole, cut) = (read_mkv(file, FILE_MAX), read_mkv(file, piece));
    if whole.failed != cut.failed {
        return Err(Differs::Failed { whole: whole.failed, cut: cut.failed });
    }
    // as text, a rate of NaN is itself
    if format!("{:?}", whole.tracks) != format!("{:?}", cut.tracks) {
        return Err(Differs::Tracks);
    }
    compare(&whole.frames, &cut.frames)
}

#[derive(PartialEq)]
struct Sample {
    track: usize,
    pts: i64,
    dts: i64,
    sync: bool,
    hidden: bool,
    span: Option<i64>,
    entry: u16,
    data: Vec<u8>,
}

fn read_mp4(head: &[u8], file: &[u8], piece: usize) -> Option<Vec<Sample>> {
    let mut reader = Mp4Reader::new(head).ok()?;
    let mut samples = Vec::new();
    let mut take = |reader: &mut Mp4Reader| {
        samples.extend(std::iter::from_fn(|| reader.next_sample()).map(|s| Sample {
            track: s.track_index,
            pts: s.pts,
            dts: s.dts,
            sync: s.sync,
            hidden: s.hidden,
            span: s.span,
            entry: s.entry,
            data: s.payload.data().to_vec(),
        }));
    };
    for part in file.chunks(piece) {
        reader.push_bytes(part);
        take(&mut reader);
    }
    reader.finish();
    take(&mut reader);
    Some(samples)
}

pub fn mp4(file: &[u8], piece: usize) -> Result<(), Differs> {
    let file = &file[..file.len().min(FILE_MAX)];
    let Some(head) = crate::mp4::head(file) else { return Ok(()) };
    let read = |piece| read_mp4(&head, file, piece);
    match (read(FILE_MAX), read(piece)) {
        (Some(whole), Some(cut)) => compare(&whole, &cut),
        (None, None) => Ok(()),
        (whole, cut) => Err(Differs::Failed { whole: whole.is_none(), cut: cut.is_none() }),
    }
}

/// Input is a knob octet, bits 0-2 pick the piece, then the file. Panics where a cut differs.
pub fn fuzz(input: &[u8], read: fn(&[u8], usize) -> Result<(), Differs>) {
    let Some((&knob, file)) = input.split_first() else { return };
    let piece = PIECES[usize::from(knob & 7)];
    if let Err(differs) = read(file, piece) {
        panic!("{differs}, cut by {piece}, {} file bytes", file.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_names_the_first_that_differs_before_the_count() {
        assert_eq!(compare(&[1, 2], &[1, 2]), Ok(()));
        assert_eq!(compare(&[1, 2, 3], &[1, 4]), Err(Differs::Nth(1)));
        assert_eq!(compare(&[1, 2, 3], &[1, 2]), Err(Differs::Count { whole: 3, cut: 2 }));
    }
}
