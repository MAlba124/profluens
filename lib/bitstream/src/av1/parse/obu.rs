//! OBUs as a decoder takes them, over the framing of [`profluens_video::av1`], and tile groups.

use std::fmt;

pub use profluens_codec_parsers::av1::{Bits, SequenceError, Truncated};
use profluens_video::av1;
pub use profluens_video::av1::{
    OBU_FRAME, OBU_FRAME_HEADER, OBU_METADATA, OBU_PADDING, OBU_REDUNDANT_FRAME_HEADER,
    OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, OBU_TILE_GROUP, OBU_TILE_LIST, Obu, ObuError,
    in_operating_point, leb128,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Av1Error {
    Truncated,
    ForbiddenBit,
    Leb128,
    ObuSize,
    NoSequenceHeader,
    NoFrameHeader,
    Profile(u8),
    Invalid(&'static str),
    MissingRef(u8),
    TileSize,
    LargeScaleTile,
}

impl fmt::Display for Av1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Av1Error::Truncated => f.write_str("data ends inside a syntax element"),
            Av1Error::ForbiddenBit => f.write_str("obu_forbidden_bit set"),
            Av1Error::Leb128 => f.write_str("leb128 too long or too large"),
            Av1Error::ObuSize => f.write_str("obu_size past the end of the unit"),
            Av1Error::NoSequenceHeader => f.write_str("frame before any sequence header"),
            Av1Error::NoFrameHeader => f.write_str("tile group without a frame header"),
            Av1Error::Profile(p) => write!(f, "seq_profile {p}"),
            Av1Error::Invalid(what) => write!(f, "{what} out of range"),
            Av1Error::MissingRef(slot) => write!(f, "reference slot {slot} holds no frame"),
            Av1Error::TileSize => f.write_str("tile sizes past the tile group"),
            Av1Error::LargeScaleTile => f.write_str("large scale tile"),
        }
    }
}

impl std::error::Error for Av1Error {}

impl From<Truncated> for Av1Error {
    fn from(_: Truncated) -> Self {
        Av1Error::Truncated
    }
}

impl From<SequenceError> for Av1Error {
    fn from(e: SequenceError) -> Self {
        match e {
            SequenceError::Truncated => Av1Error::Truncated,
            SequenceError::Profile(profile) => Av1Error::Profile(profile),
            SequenceError::Invalid(what) => Av1Error::Invalid(what),
        }
    }
}

impl From<ObuError> for Av1Error {
    fn from(e: ObuError) -> Self {
        match e {
            ObuError::Truncated => Av1Error::Truncated,
            ObuError::Leb128 => Av1Error::Leb128,
            ObuError::Size => Av1Error::ObuSize,
        }
    }
}

/// [`av1::next_obu`] that refuses the forbidden bit.
pub fn next_obu(data: &[u8]) -> Result<(Obu<'_>, usize), Av1Error> {
    let (obu, len) = av1::next_obu(data)?;
    if obu.forbidden {
        return Err(Av1Error::ForbiddenBit);
    }
    Ok((obu, len))
}

/// The OBUs of `data` up to the first one a decoder refuses.
pub fn obus(data: &[u8]) -> impl Iterator<Item = Obu<'_>> {
    av1::obus(data).map_while(|obu| obu.ok().filter(|o| !o.forbidden))
}

pub fn le(data: &[u8], n: usize) -> Option<u32> {
    let b = data.get(..n)?;
    Some(b.iter().enumerate().fold(0u32, |v, (i, &x)| v | u32::from(x) << (8 * i)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tile {
    pub offset: u32,
    pub size: u32,
    pub row: u16,
    pub col: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileGroup {
    pub tg_start: u16,
    pub tg_end: u16,
    pub data_offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileLayout {
    pub cols: u16,
    pub rows: u16,
    pub cols_log2: u8,
    pub rows_log2: u8,
    pub size_bytes: u8,
}

pub fn tile_group(
    payload: &[u8],
    t: &TileLayout,
    tiles: &mut Vec<Tile>,
) -> Result<TileGroup, Av1Error> {
    let num_tiles = u32::from(t.cols) * u32::from(t.rows);
    let mut r = Bits::new(payload);
    let present = num_tiles > 1 && r.flag()?;
    let (tg_start, tg_end) = if present {
        let bits = u32::from(t.cols_log2) + u32::from(t.rows_log2);
        (r.f(bits)?, r.f(bits)?)
    } else {
        (0, num_tiles.saturating_sub(1))
    };
    if tg_end < tg_start || tg_end >= num_tiles {
        return Err(Av1Error::Invalid("tg_end"));
    }
    r.byte_align();
    let data_offset = r.pos() / 8;
    let data = payload.get(data_offset..).ok_or(Av1Error::Truncated)?;
    let n = usize::from(t.size_bytes);
    let mut at = 0usize;
    for num in tg_start..=tg_end {
        let (row, col) = ((num / u32::from(t.cols)) as u16, (num % u32::from(t.cols)) as u16);
        let size = if num == tg_end {
            data.len().checked_sub(at).ok_or(Av1Error::TileSize)?
        } else {
            let s = le(data.get(at..).ok_or(Av1Error::TileSize)?, n).ok_or(Av1Error::TileSize)?
                as usize
                + 1;
            at += n;
            s
        };
        if at + size > data.len() || size == 0 {
            return Err(Av1Error::TileSize);
        }
        tiles.push(Tile { offset: at as u32, size: size as u32, row, col });
        at += size;
    }
    Ok(TileGroup { tg_start: tg_start as u16, tg_end: tg_end as u16, data_offset })
}

#[cfg(test)]
// Test vectors.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn a_decoder_refuses_the_forbidden_bit() {
        assert_eq!(next_obu(&[0x92, 0x00]), Err(Av1Error::ForbiddenBit));
        assert_eq!(next_obu(&[0x12, 0x05, 0]), Err(Av1Error::ObuSize));
        assert_eq!(next_obu(&[0x12, 0x80]), Err(Av1Error::Truncated));
        assert_eq!(next_obu(&[]), Err(Av1Error::Truncated));
        let (obu, len) = next_obu(&[0x0A, 0x01, 0xAA, 0xBB]).unwrap();
        assert_eq!((obu.obu_type, obu.payload, len), (OBU_SEQUENCE_HEADER, &[0xAA][..], 3));
        assert_eq!(le(&[0x34, 0x12, 0xFF], 2), Some(0x1234));
    }

    #[test]
    fn a_tile_group_gives_its_tiles() {
        let layout = TileLayout { cols: 2, rows: 2, cols_log2: 1, rows_log2: 1, size_bytes: 2 };
        // flag 1, tg_start 01, tg_end 11, aligned: 1011 1000.
        let mut p = vec![0b1011_1000];
        p.extend_from_slice(&[2, 0, 9, 9, 9]);
        p.extend_from_slice(&[0, 0, 7]);
        p.extend_from_slice(&[5, 5]);
        let mut tiles = Vec::new();
        let tg = tile_group(&p, &layout, &mut tiles).unwrap();
        assert_eq!((tg.tg_start, tg.tg_end, tg.data_offset), (1, 3, 1));
        assert_eq!(
            tiles,
            [
                Tile { offset: 2, size: 3, row: 0, col: 1 },
                Tile { offset: 7, size: 1, row: 1, col: 0 },
                Tile { offset: 8, size: 2, row: 1, col: 1 },
            ]
        );
        let mut short = p.clone();
        short[1] = 40;
        assert_eq!(tile_group(&short, &layout, &mut tiles), Err(Av1Error::TileSize));
        let one = TileLayout { cols: 1, rows: 1, cols_log2: 0, rows_log2: 0, size_bytes: 4 };
        tiles.clear();
        let tg = tile_group(&[1, 2, 3], &one, &mut tiles).unwrap();
        assert_eq!((tg.tg_start, tg.tg_end, tg.data_offset), (0, 0, 0));
        assert_eq!(tiles, [Tile { offset: 0, size: 3, row: 0, col: 0 }]);
    }
}
