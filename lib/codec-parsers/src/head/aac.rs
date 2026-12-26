//! The AudioSpecificConfig (ISO/IEC 14496-3) and its USAC part (ISO/IEC 23003-3).

use crate::bits::BitReader;

const OBJECT_ESCAPE: u32 = 31;
const OBJECT_SBR: u32 = 5;
const OBJECT_PS: u32 = 29;
const OBJECT_ER_BSAC: u32 = 22;
const OBJECT_ER_LC: u32 = 17;
const OBJECT_ER_LD: u32 = 23;
const OBJECT_USAC: u32 = 42;
const LAST_SAMPLING_INDEX: u32 = 12;
const EXPLICIT_RATE: u32 = 15;
const EXPLICIT_CHANNELS: u32 = 15;
const USAC_EXPLICIT_RATE: u32 = 0x1F;
const USAC_RESERVED_RATES: [u32; 5] = [13, 14, 28, 29, 30];
const USAC_MAX_CHANNELS: u32 = 64;
const USAC_MAX_ELEMENTS: u32 = 64;
const SINGLE: u8 = 0;
const PAIR: u8 = 1;
const LFE: u8 = 2;
const MPS_BANDS: [u32; 8] = [0, 28, 20, 14, 10, 7, 5, 4];
const MPS_TEMPORAL_SHAPE_ENVELOPE: u32 = 2;
const EXT_ELEMENT_FILL: u32 = 0;
const EXT_ELEMENT_DRC: u32 = 4;
const CONFIG_EXT_LOUDNESS: u32 = 2;
const CONFIG_EXT_STREAM_ID: u32 = 7;
const LOUDNESS_EXT_EQ: u32 = 1;
const DRC_LIMITER_EFFECTS: u32 = 3 << 10;

/// Whether ffmpeg opens a decoder on this AudioSpecificConfig, a USAC one read to its end.
pub(super) fn config_whole(asc: &[u8]) -> bool {
    let mut reader = BitReader::new(asc);
    whole(&mut reader).is_some() && !reader.overran()
}

fn object_type(reader: &mut BitReader<'_>) -> u32 {
    match reader.u(5) {
        OBJECT_ESCAPE => 32 + reader.u(6),
        object => object,
    }
}

fn whole(reader: &mut BitReader<'_>) -> Option<()> {
    let mut object = object_type(reader);
    let sampling = reader.u(4);
    let channels = reader.u(4);
    if sampling > LAST_SAMPLING_INDEX || channels == EXPLICIT_CHANNELS {
        return None;
    }
    if object == OBJECT_USAC {
        return usac_config(reader, channels);
    }
    if channels != 0 && default_layout(channels).is_none() {
        return None;
    }
    if object == OBJECT_SBR || object == OBJECT_PS {
        if reader.u(4) == EXPLICIT_RATE {
            reader.u(24);
        }
        object = object_type(reader);
        if object == OBJECT_ER_BSAC {
            reader.u(4);
        }
    }
    let error_resilient = matches!(object, OBJECT_ER_LC | OBJECT_ER_LD);
    if !(matches!(object, 1..=4) || error_resilient)
        || (object == OBJECT_ER_LD && !(3..=7).contains(&sampling))
    {
        return None;
    }
    reader.u(1);
    if reader.flag() {
        reader.u(14);
    }
    let extension = reader.flag();
    if channels == 0 {
        reader.u(4);
        program_config(reader)?;
    }
    if extension {
        if error_resilient && reader.u(3) != 0 {
            return None;
        }
        reader.u(1);
    }
    if error_resilient && reader.u(2) != 0 {
        return None;
    }
    Some(())
}

fn program_config(reader: &mut BitReader<'_>) -> Option<()> {
    reader.u(2 + 4);
    let (front, side, back) = (reader.u(4), reader.u(4), reader.u(4));
    let (lfe, assoc, coupling) = (reader.u(2), reader.u(3), reader.u(4));
    for width in [4, 4, 3] {
        if reader.flag() {
            reader.u(width);
        }
    }
    for _ in 0..5 * (front + side + back + coupling) + 4 * (lfe + assoc) {
        reader.u(1);
    }
    let misaligned = reader.bit_pos() % 8;
    if misaligned != 0 {
        reader.u(8 - misaligned as u32);
    }
    for _ in 0..reader.u(8) {
        reader.u(8);
    }
    Some(())
}

fn default_layout(index: u32) -> Option<&'static [u8]> {
    const S: u8 = SINGLE;
    const C: u8 = PAIR;
    const L: u8 = LFE;
    Some(match index {
        1 => &[S],
        2 => &[C],
        3 => &[S, C],
        4 => &[S, C, S],
        5 => &[S, C, C],
        6 => &[S, C, C, L],
        7 => &[S, C, C, C, L],
        11 => &[S, C, C, S, L],
        12 => &[S, C, C, C, L],
        13 => &[S, C, C, C, C, S, L, L, S, C, C, S, C, S, S, C],
        14 => &[S, C, C, L, C],
        _ => return None,
    })
}

fn escaped(reader: &mut BitReader<'_>, first: u32, second: u32, third: u32) -> u32 {
    let value = reader.u(first);
    if value < (1 << first) - 1 {
        return value;
    }
    let more = reader.u(second);
    let extra = if third != 0 && more == (1 << second) - 1 { reader.u(third) } else { 0 };
    value + more + extra
}

fn skip(reader: &mut BitReader<'_>, bits: u64) {
    let mut left = bits;
    while left > 0 {
        let step = left.min(32) as u32;
        reader.u(step);
        left -= u64::from(step);
    }
}

fn skip_sized(reader: &mut BitReader<'_>, start: usize, bits: u64) -> Option<()> {
    let used = (reader.bit_pos() - start) as u64;
    skip(reader, bits.checked_sub(used)?);
    Some(())
}

fn usac_config(reader: &mut BitReader<'_>, outer_channels: u32) -> Option<()> {
    match reader.u(5) {
        USAC_EXPLICIT_RATE if reader.u(24) == 0 => return None,
        rate if USAC_RESERVED_RATES.contains(&rate) => return None,
        _ => {}
    }
    let frame_length_index = reader.u(3);
    if matches!(frame_length_index, 2 | 4) {
        return None;
    }
    let sbr = frame_length_index == 3;
    let channel_index = reader.u(5);
    if outer_channels != 0 && outer_channels != channel_index {
        return None;
    }
    let (channels, layout) = match channel_index {
        0 => {
            let outputs = escaped(reader, 5, 8, 16);
            if !(1..=USAC_MAX_CHANNELS).contains(&outputs) {
                return None;
            }
            for _ in 0..outputs {
                reader.u(5);
            }
            (outputs, None)
        }
        index => {
            let layout = default_layout(index)?;
            (layout.iter().map(|&kind| if kind == PAIR { 2 } else { 1 }).sum(), Some(layout))
        }
    };
    let elements = escaped(reader, 4, 8, 16) + 1;
    if elements > USAC_MAX_ELEMENTS {
        return None;
    }
    let mut mapped = 0usize;
    for _ in 0..elements {
        let kind = reader.u(2) as u8;
        if matches!(kind, SINGLE | PAIR | LFE) {
            if mapped as u32 >= channels
                || layout.is_some_and(|layout| layout.get(mapped) != Some(&kind))
            {
                return None;
            }
            mapped += 1;
        }
        match kind {
            SINGLE => {
                core(reader)?;
                if sbr {
                    usac_sbr(reader)?;
                }
            }
            PAIR => {
                core(reader)?;
                if sbr {
                    usac_sbr(reader)?;
                    match reader.u(2) {
                        0 => {}
                        stereo => mps212(reader, stereo)?,
                    }
                }
            }
            LFE => {}
            _ => {
                let kind = escaped(reader, 4, 8, 16);
                let config_bits = 8 * u64::from(escaped(reader, 4, 8, 16));
                if reader.flag() {
                    escaped(reader, 8, 16, 0);
                }
                reader.u(1);
                match kind {
                    EXT_ELEMENT_FILL => {}
                    EXT_ELEMENT_DRC => {
                        let start = reader.bit_pos();
                        drc_config(reader)?;
                        skip_sized(reader, start, config_bits)?;
                    }
                    _ => skip(reader, config_bits),
                }
            }
        }
    }
    if layout.is_some_and(|layout| layout.len() != mapped) {
        return None;
    }
    if reader.flag() {
        for _ in 0..escaped(reader, 2, 4, 8) + 1 {
            let kind = escaped(reader, 4, 8, 16);
            let len = escaped(reader, 4, 8, 16);
            match kind {
                CONFIG_EXT_LOUDNESS => loudness_set(reader)?,
                CONFIG_EXT_STREAM_ID => {
                    reader.u(16);
                }
                _ => skip(reader, 8 * u64::from(len)),
            }
        }
    }
    Some(())
}

fn core(reader: &mut BitReader<'_>) -> Option<()> {
    let time_warped = reader.flag();
    reader.u(1);
    (!time_warped).then_some(())
}

fn usac_sbr(reader: &mut BitReader<'_>) -> Option<()> {
    if reader.u(3) != 0 {
        return None;
    }
    reader.u(8);
    let (extra1, extra2) = (reader.flag(), reader.flag());
    if extra1 {
        reader.u(5);
    }
    if extra2 {
        reader.u(6);
    }
    Some(())
}

fn mps212(reader: &mut BitReader<'_>, stereo: u32) -> Option<()> {
    let bands = MPS_BANDS[reader.u(3) as usize];
    if bands == 0 {
        return None;
    }
    reader.u(3);
    let temporal_shape = reader.u(2);
    reader.u(2 + 1 + 1);
    if reader.flag() && reader.u(5) > bands {
        return None;
    }
    if stereo >= 2 {
        if reader.u(5) > bands {
            return None;
        }
        reader.u(1);
    }
    if temporal_shape == MPS_TEMPORAL_SHAPE_ENVELOPE {
        reader.u(1);
    }
    Some(())
}

fn loudness_set(reader: &mut BitReader<'_>) -> Option<()> {
    loudness_infos(reader, false);
    if reader.flag() {
        loop {
            let kind = reader.u(4);
            if kind == 0 {
                break;
            }
            let size_bits = reader.u(4) + 4;
            let bits = u64::from(reader.u(size_bits)) + 1;
            let start = reader.bit_pos();
            if kind == LOUDNESS_EXT_EQ {
                loudness_infos(reader, true);
            }
            skip_sized(reader, start, bits)?;
        }
    }
    Some(())
}

fn loudness_infos(reader: &mut BitReader<'_>, v1: bool) {
    let count = reader.u(6) + reader.u(6);
    for _ in 0..count {
        reader.u(if v1 { 6 + 6 + 7 } else { 6 + 7 });
        if reader.flag() {
            reader.u(12);
        }
        if reader.flag() {
            reader.u(12 + 4 + 2);
        }
        for _ in 0..reader.u(4) {
            let method = reader.u(4);
            reader.u(match method {
                7 => 5,
                8 => 2,
                _ => 8,
            });
            reader.u(4 + 2);
        }
    }
}

fn drc_config(reader: &mut BitReader<'_>) -> Option<()> {
    if reader.flag() {
        reader.u(18);
    }
    let downmixes = reader.u(7);
    let (coefficients, instructions) =
        if reader.flag() { (reader.u(3), reader.u(4)) } else { (0, 0) };
    let (uni_coefficients, uni_instructions) = (reader.u(3), reader.u(6));
    if uni_coefficients != 0 || uni_instructions != 0 {
        return Some(());
    }
    let base_channels = u64::from(reader.u(7));
    if reader.flag() && reader.u(8) == 0 {
        skip(reader, 7 * base_channels);
    }
    for _ in 0..downmixes {
        reader.u(7);
        let targets = u64::from(reader.u(7));
        reader.u(8);
        if reader.flag() {
            skip(reader, 4 * targets * base_channels);
        }
    }
    for _ in 0..coefficients {
        reader.u(4 + 7);
    }
    for _ in 0..instructions {
        reader.u(6 + 4 + 7);
        if reader.flag() {
            for _ in 0..reader.u(3) {
                reader.u(7);
            }
        }
        if reader.u(16) & DRC_LIMITER_EFFECTS == 0 && reader.flag() {
            reader.u(8);
        }
        if reader.flag() {
            reader.u(6);
            if reader.flag() {
                reader.u(6);
            }
        }
    }
    if reader.flag() {
        loop {
            let kind = reader.u(4);
            if kind == 0 {
                break;
            }
            let size_bits = reader.u(4) + 4;
            let bits = u64::from(reader.u(size_bits)) + 1;
            skip(reader, bits);
        }
    }
    Some(())
}
