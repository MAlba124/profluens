//! Which two H.264 field pictures make one frame (7.4.1.2.4), read from the slice headers. For a
//! container or a sender that counts frames where the stream holds fields.

// The sets are kept once per run, a picture allocates only the lists of its slice header.
#![allow(clippy::disallowed_methods)]

use crate::bits::{BitReader, de_emulate};
use crate::h264parse::{self, Pps, Sps};
use crate::prefixed;

const SLICE: u8 = 1;
const PARTITION_A: u8 = 2;
const IDR: u8 = 5;
const MMCO_RESET: u32 = 5;
/// Holds the three numbers a slice header starts with.
const SLICE_PREFIX: usize = 16;

/// What the first slice of a field says of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slice {
    pub field: bool,
    pub bottom: bool,
    pub reference: bool,
    pub idr: bool,
    pub resets: bool,
    pub frame_num: u32,
}

/// What one access unit holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coded {
    Frame,
    Field(Slice),
    BothFields,
    /// No slice, or one whose sets are not known.
    Unknown,
}

/// The parsed parameter sets a slice header is read with.
#[derive(Default)]
pub struct FieldSets {
    sps: Vec<Sps>,
    pps: Vec<Pps>,
}

impl FieldSets {
    /// The sets of an avcC, those that parse.
    pub fn of(avcc: &[u8]) -> Self {
        let mut sets = FieldSets::default();
        let _ = prefixed::avcc(avcc, |start, end| {
            let Some(nal) = avcc.get(start..end).filter(|nal| !nal.is_empty()) else {
                return;
            };
            match nal[0] & 0x1f {
                7 => sets.sps.extend(h264parse::parse_sps(nal)),
                8 => {
                    let chroma = sets.sps.first().map_or(1, |sps| sps.chroma_format_idc);
                    sets.pps.extend(h264parse::parse_pps_for(nal, chroma));
                }
                _ => {}
            }
        });
        sets
    }

    fn slice(&self, nal: &[u8]) -> Option<(h264parse::SliceHeader, u8)> {
        let mut prefix = [0u8; SLICE_PREFIX];
        let len = de_emulate(nal.get(1..)?, &mut prefix);
        let mut reader = BitReader::new(&prefix[..len]);
        reader.ue();
        reader.ue();
        let pps_id = reader.ue();
        let pps = self.pps.iter().find(|pps| pps.pic_parameter_set_id == pps_id)?;
        let sps =
            self.sps.iter().find(|sps| sps.seq_parameter_set_id == pps.seq_parameter_set_id)?;
        let (nal_type, ref_idc) = (nal[0] & 0x1f, (nal[0] >> 5) & 3);
        Some((h264parse::parse_slice_header(nal, nal_type, ref_idc, sps, pps)?, ref_idc))
    }

    /// What the NALs `kept` of the unit `au` hold, see [`crate::config::scan_unit`].
    pub fn coded(&self, au: &[u8], kept: &[(usize, usize)]) -> Coded {
        let mut first: Option<Slice> = None;
        for &(start, end) in kept {
            let Some(nal) = au.get(start..end).filter(|nal| nal.len() > 1) else {
                continue;
            };
            let nal_type = nal[0] & 0x1f;
            let starts_picture = nal[1] & 0x80 != 0;
            if !matches!(nal_type, SLICE | PARTITION_A | IDR)
                || (first.is_some() && !starts_picture)
            {
                continue;
            }
            let Some((header, ref_idc)) = self.slice(nal) else {
                return Coded::Unknown;
            };
            let slice = Slice {
                field: header.field_pic_flag,
                bottom: header.bottom_field_flag,
                reference: ref_idc != 0,
                idr: header.is_idr,
                resets: header.mmco_ops.iter().any(|op| op.op == MMCO_RESET),
                frame_num: header.frame_num,
            };
            match first {
                None if !slice.field => return Coded::Frame,
                None => first = Some(slice),
                Some(first) if slice.field && slice.bottom != first.bottom => {
                    return Coded::BothFields;
                }
                Some(_) => {}
            }
        }
        first.map_or(Coded::Unknown, Coded::Field)
    }
}

/// Whether `next` is the other field of the frame `first` starts.
fn second_of(first: Slice, next: Slice) -> bool {
    let frame_num = if first.resets { 0 } else { first.frame_num };
    first.bottom != next.bottom
        && first.reference == next.reference
        && !next.idr
        && !next.resets
        && next.frame_num == frame_num
}

/// `field` for a first or lone field, `second_field` for the one that ends a frame, neither for a
/// whole frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FieldFacts {
    pub field: bool,
    pub second_field: bool,
}

/// Pairs the fields of a stream in decode order.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pairing {
    pending: Option<Slice>,
}

impl Pairing {
    pub fn next(&mut self, coded: Coded) -> FieldFacts {
        let pending = self.pending.take();
        match coded {
            Coded::Field(slice) if pending.is_some_and(|first| second_of(first, slice)) => {
                FieldFacts { field: false, second_field: true }
            }
            Coded::Field(slice) => {
                self.pending = Some(slice);
                FieldFacts { field: true, second_field: false }
            }
            Coded::Frame | Coded::BothFields | Coded::Unknown => FieldFacts::default(),
        }
    }

    pub fn clear(&mut self) {
        self.pending = None;
    }
}

#[cfg(test)]
mod tests;
