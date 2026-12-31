//! The codec head a decoder opens with, of one form a family whatever the container held. A NAL
//! codec's is an avcC or hvcC with four byte lengths, kept in step with the parameter sets that
//! come in band. Untrusted bytes, a head no decoder could start from is refused.

// Cold path, once per track and per change of its head.
#![allow(clippy::disallowed_methods)]

use std::fmt;

use profluens_video::av1::{OBU_METADATA, next_obu, obus};

use crate::annexb::start_codes;
use crate::bits::{BitReader, de_emulate};
use crate::config::{self, ConfigError, NalCodec, NalKind};
use crate::flac::{self, STREAMINFO_LEN};
use crate::mpeg::vol_prefix;
use crate::param_sets::{self, ParamSets, Put, avcc_extended, hevc_layer};
use crate::record::nal_head_from_config;
use crate::{asc, h264parse, h265parse, prefixed};

mod aac;
mod vorbis;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadError {
    ParamSets(ConfigError),
    Record,
    Av1,
    Opus,
    Vorbis,
    Flac,
    Aac,
    Alac,
}

impl fmt::Display for HeadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParamSets(e) => write!(f, "parameter sets make no record, {e}"),
            Self::Record => f.write_str("an avcC or hvcC ends early"),
            Self::Av1 => f.write_str("no av1C or a broken sequence header"),
            Self::Opus => f.write_str("no whole OpusHead or a channel mapping out of bounds"),
            Self::Vorbis => {
                f.write_str("not the three Vorbis headers or a broken identification header")
            }
            Self::Flac => f.write_str("no STREAMINFO or one without block sizes or a rate"),
            Self::Aac => f.write_str("no AudioSpecificConfig that parses"),
            Self::Alac => f.write_str("no ALACSpecificConfig or one without a frame length"),
        }
    }
}

impl std::error::Error for HeadError {}

/// The codec of a family whose units are NALs in Annex B.
pub fn nal_codec(family: &str) -> Option<NalCodec> {
    match family {
        "h264/annexb" => Some(NalCodec::H264),
        "h265/annexb" => Some(NalCodec::H265),
        _ => None,
    }
}

/// The head of `raw`, as a container stores it, in the family's one form. Empty for a family
/// without one.
pub fn head(family: &str, raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    if let Some(codec) = nal_codec(family) {
        return nal(codec, raw, Source::Head);
    }
    match family {
        "av1" => av1(raw),
        "mpeg4/asp" => Ok(vol_prefix(raw).unwrap_or(&[]).to_vec()),
        "opus" => opus(raw),
        "vorbis" => vorbis(raw),
        "flac" | "flac/ogg" => flac(raw),
        "aac" => aac(raw),
        "alac" => alac(raw),
        _ => Ok(Vec::new()),
    }
}

/// Whether the head may change in band.
pub fn in_band(family: &str) -> bool {
    nal_codec(family).is_some() || family == "mpeg4/asp"
}

/// The head the sets of `bytes` make alone, empty where they make none.
pub fn run_head(family: &str, bytes: &[u8]) -> Vec<u8> {
    if let Some(codec) = nal_codec(family) {
        return nal(codec, bytes, Source::Unit).unwrap_or_default();
    }
    match family {
        "mpeg4/asp" => vol_prefix(bytes).unwrap_or(&[]).to_vec(),
        _ => Vec::new(),
    }
}

/// Calls `visit` with each SPS extension of the avcC `rec`. False for one cut short.
fn avcc_extensions<'a>(rec: &'a [u8], mut visit: impl FnMut(&'a [u8])) -> bool {
    let entry = |at: usize| {
        let len = usize::from(u16::from_be_bytes([*rec.get(at)?, *rec.get(at + 1)?]));
        rec.get(at + 2..at + 2 + len)
    };
    let entries_end =
        |at: usize, count: usize| (0..count).try_fold(at, |at, _| Some(at + 2 + entry(at)?.len()));
    let Some(sps_count) = rec.get(5).map(|byte| usize::from(byte & 0x1F)) else {
        return false;
    };
    let Some(pps_at) = entries_end(6, sps_count) else {
        return false;
    };
    let Some(sets_end) =
        rec.get(pps_at).and_then(|&count| entries_end(pps_at + 1, usize::from(count)))
    else {
        return false;
    };
    let profile = rec.get(1).copied().unwrap_or_default();
    if sets_end == rec.len() || !avcc_extended(profile) {
        return true;
    }
    let Some(&ext_count) = rec.get(sets_end + 3) else {
        return false;
    };
    let ends = (0..ext_count).try_fold(sets_end + 4, |at, _| {
        let ext = entry(at)?;
        if ext.first().is_some_and(|&b0| NalCodec::H264.kind(b0) == NalKind::SpsExt) {
            visit(ext);
        }
        Some(at + 2 + ext.len())
    });
    ends.is_some()
}

/// Calls `visit` with each NAL unit of the avcC or hvcC `rec`. The length size, `None` for one cut
/// short, an avcC in its SPS extensions too.
fn each_set<'a>(codec: NalCodec, rec: &'a [u8], mut visit: impl FnMut(&'a [u8])) -> Option<u8> {
    let mut each = |start: usize, end: usize| {
        if start < end {
            visit(&rec[start..end]);
        }
    };
    match codec {
        NalCodec::H264 => prefixed::avcc(rec, &mut each).filter(|_| avcc_extensions(rec, visit)),
        NalCodec::H265 => prefixed::hvcc(rec, each),
    }
}

fn hevc_sub_layers(sps: &[u8]) -> Option<u8> {
    let byte = sps.get(2).filter(|_| hevc_layer(sps) == Some(0))?;
    Some((byte >> 1) & 7).filter(|&sub| u32::from(sub) < param_sets::HEVC_SUB_LAYERS_MAX)
}

fn is_param_set(codec: NalCodec, nal: &[u8]) -> bool {
    codec.kind(nal[0]).is_param_set()
}

fn is_sps(codec: NalCodec, nal: &[u8]) -> bool {
    codec.kind(nal[0]) == NalKind::Sps
}

/// [`sets_differ`] for a unit behind lengths, false for one that ends early.
pub fn sets_differ_prefixed(codec: NalCodec, rec: &[u8], au: &[u8], length_size: u8) -> bool {
    if !(1..=4).contains(&length_size) {
        return false;
    }
    let mut differs = false;
    let mut unsearched = param_sets::UNIT_SETS_MAX;
    let mut walked_end = 0usize;
    prefixed::for_each(au, length_size, |start, end| {
        walked_end = end;
        if differs || unsearched == 0 {
            return;
        }
        let Some(nal) = au.get(start..end).filter(|unit| !unit.is_empty()) else {
            return;
        };
        if !is_param_set(codec, nal) {
            return;
        }
        unsearched -= 1;
        differs = !record_holds(codec, rec, nal);
    });
    walked_end == au.len() && differs
}

/// [`run_head_over`] for a unit behind lengths, empty for one that ends early.
pub fn run_head_over_prefixed(family: &str, rec: &[u8], au: &[u8], length_size: u8) -> Vec<u8> {
    let Some(codec) = nal_codec(family) else {
        return run_head(family, au);
    };
    if !(1..=4).contains(&length_size) {
        return Vec::new();
    }
    let mut sets = ParamSets::new(codec);
    let mut put = Ok(());
    let mut walked_end = 0usize;
    prefixed::for_each(au, length_size, |start, end| {
        walked_end = end;
        if let Some(nal) = au.get(start..end).filter(|_| put.is_ok()) {
            put = sets.put(nal, Put::Replace);
        }
    });
    if walked_end != au.len() || put.is_err() {
        return Vec::new();
    }
    over_record(sets, codec, rec)
}

fn over_record(mut sets: ParamSets, codec: NalCodec, rec: &[u8]) -> Vec<u8> {
    if sets.is_empty() {
        return Vec::new();
    }
    if each_set(codec, rec, |_| {}).is_some() {
        let mut carried = Ok(());
        let own_sei = sets.has_sei();
        let _ = each_set(codec, rec, |set| {
            carried = match carried {
                Ok(()) if own_sei => sets.put(set, Put::Keep),
                Ok(()) => sets.put_of_head(set, Put::Keep),
                failed => failed,
            };
        });
        if carried.is_err() {
            return Vec::new();
        }
    }
    sets.record().unwrap_or_default()
}

fn record_holds(codec: NalCodec, rec: &[u8], nal: &[u8]) -> bool {
    // the avcC of such a profile has no place for one
    let unheld = rec.get(1).is_some_and(|&profile| !avcc_extended(profile));
    if codec == NalCodec::H264 && unheld && codec.kind(nal[0]) == NalKind::SpsExt {
        return true;
    }
    let mut found = false;
    let whole = each_set(codec, rec, |set| found = found || set == nal).is_some();
    whole && found
}

/// Whether the Annex B `au` holds a parameter set the record `rec` does not, from as many of its
/// first sets as H.264 has ids.
pub fn sets_differ(codec: NalCodec, rec: &[u8], au: &[u8]) -> bool {
    let mut unsearched = param_sets::UNIT_SETS_MAX;
    piece_differs(codec, rec, au, &mut unsearched)
}

fn piece_differs(codec: NalCodec, rec: &[u8], piece: &[u8], unsearched: &mut usize) -> bool {
    let nals = config::nal_ranges(piece).map(|(start, end)| &piece[start..end]);
    for nal in nals.filter(|nal| is_param_set(codec, nal)) {
        if *unsearched == 0 {
            return false;
        }
        *unsearched -= 1;
        if !record_holds(codec, rec, nal) {
            return true;
        }
    }
    false
}

/// [`sets_differ`] over the bytes between the NALs `kept` of [`config::scan_unit`], where the sets
/// are.
pub fn sets_differ_around(codec: NalCodec, rec: &[u8], au: &[u8], kept: &[(usize, usize)]) -> bool {
    let mut from = 0;
    let mut unsearched = param_sets::UNIT_SETS_MAX;
    for &(begin, end) in kept.iter().chain(std::iter::once(&(au.len(), au.len()))) {
        match au.get(from..begin) {
            Some(gap) if piece_differs(codec, rec, gap, &mut unsearched) => return true,
            Some(_) => from = end,
            None => return sets_differ(codec, rec, au),
        }
    }
    false
}

/// The head `rec` with the sets of `au` in place of those of their ids, empty where `au`
/// has none or they make no record.
pub fn run_head_over(family: &str, rec: &[u8], au: &[u8]) -> Vec<u8> {
    let Some(codec) = nal_codec(family) else {
        return run_head(family, au);
    };
    let mut sets = ParamSets::new(codec);
    for (start, end) in config::nal_ranges(au) {
        if sets.put(&au[start..end], Put::Replace).is_err() {
            return Vec::new();
        }
    }
    over_record(sets, codec, rec)
}

/// The profile and level a head of [`head`] states, 0 where it states none.
pub fn profile_level(family: &str, head: &[u8]) -> (u8, u8) {
    match family {
        "h264/annexb" => match head {
            [1, profile, _, level, ..] => (*profile, *level),
            _ => (0, 0),
        },
        "h265/annexb" => match head {
            [1, profile, _, _, _, _, _, _, _, _, _, _, level, ..] => (profile & 0x1F, *level),
            _ => (0, 0),
        },
        "av1" => match head {
            [AV1C_MARKER, byte, ..] => (byte >> 5, byte & 0x1F),
            _ => (0, 0),
        },
        "mpeg4/asp" => {
            let profile = start_codes(head).find_map(|at| match head[at + 3..] {
                [0xB0, profile, ..] => Some(profile),
                _ => None,
            });
            (profile.unwrap_or(0), 0)
        }
        "aac" => match asc::parse(head) {
            Some(asc) if asc.ps => (29, 0),
            Some(asc) if asc.sbr => (5, 0),
            Some(asc) => (asc.object, 0),
            None => (0, 0),
        },
        _ => (0, 0),
    }
}

/// The first SPS of a whole record.
pub fn first_sps(codec: NalCodec, rec: &[u8]) -> Option<&[u8]> {
    let mut sps = None;
    each_set(codec, rec, |set| {
        if sps.is_none() && is_sps(codec, set) {
            sps = Some(set);
        }
    })?;
    sps
}

/// What the first SPS of a record states of a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpsPicture {
    pub width: u32,
    pub height: u32,
    pub depth: u8,
    /// The sample aspect ratio, a 0 in it where none is stated.
    pub sar: (u16, u16),
}

pub fn picture(codec: NalCodec, rec: &[u8]) -> Option<SpsPicture> {
    let sps = first_sps(codec, rec)?;
    Some(match codec {
        NalCodec::H264 => {
            let parsed = h264parse::parse_sps(sps)?;
            SpsPicture {
                width: parsed.width(),
                height: parsed.height(),
                depth: (parsed.bit_depth_luma_minus8 + 8).min(16) as u8,
                sar: parsed.sar,
            }
        }
        NalCodec::H265 => {
            let parsed = h265parse::parse_sps(sps)?;
            SpsPicture {
                width: parsed.display_width(),
                height: parsed.display_height(),
                depth: parsed.depth(),
                sar: parsed.sar,
            }
        }
    })
}

/// Whether an H.264 frame may come as two field pictures. True unless every SPS says frames only.
pub fn field_pictures(codec: NalCodec, rec: &[u8]) -> bool {
    if codec != NalCodec::H264 {
        return false;
    }
    let mut frames_only = None;
    let whole = each_set(codec, rec, |set| {
        if is_sps(codec, set) {
            let frames = h264parse::parse_sps(set).is_some_and(|sps| sps.frame_mbs_only_flag);
            frames_only = Some(frames_only.unwrap_or(true) && frames);
        }
    });
    whole.is_none() || frames_only != Some(true)
}

pub const DEPTH_NOT_KNOWN: u8 = 16;
const DEPTH_MAX: u32 = 16;

/// How many pictures a decoder holds back to put them in order, [`DEPTH_NOT_KNOWN`] where the head
/// does not say.
pub fn reorder_depth(family: &str, head: &[u8]) -> u8 {
    let codec = match family {
        "av1" | "vp9" | "vp8" => return 0,
        "mpeg4/asp" => return 1,
        _ => match nal_codec(family) {
            Some(codec) => codec,
            None => return DEPTH_NOT_KNOWN,
        },
    };
    let mut depth = None;
    let whole = each_set(codec, head, |set| {
        if !is_sps(codec, set) {
            return;
        }
        let stated = match codec {
            NalCodec::H264 => h264parse::parse_sps(set).map(|sps| sps.num_reorder_frames()),
            NalCodec::H265 => hevc_reorder(set),
        };
        if let Some(stated) = stated {
            depth = Some(depth.unwrap_or(0).max(stated.min(DEPTH_MAX)));
        }
    });
    match (whole, depth) {
        (Some(_), Some(depth)) => depth as u8,
        _ => DEPTH_NOT_KNOWN,
    }
}

fn hevc_reorder(nal: &[u8]) -> Option<u32> {
    let mut rbsp = [0u8; param_sets::HEVC_SPS_PREFIX];
    let len = de_emulate(nal.get(2..)?, &mut rbsp);
    let mut reader = BitReader::new(&rbsp[..len]);
    let sub_layers_minus1 = param_sets::hevc_sps_to_id(&mut reader)?;
    reader.ue();
    if reader.ue() == 3 {
        reader.u(1);
    }
    reader.ue();
    reader.ue();
    if reader.flag() {
        for _ in 0..4 {
            reader.ue();
        }
    }
    reader.ue();
    reader.ue();
    reader.ue();
    let every_layer = reader.flag();
    let first = if every_layer { 0 } else { sub_layers_minus1 };
    let mut reorder = 0;
    for _ in first..=sub_layers_minus1 {
        reader.ue();
        reorder = reader.ue();
        reader.ue();
    }
    (!reader.overran()).then_some(reorder)
}

/// A codec head as Annex B parameter sets.
pub fn annexb_sets(codec: NalCodec, raw: &[u8]) -> Vec<u8> {
    match raw.first() {
        Some(1) => nal_head_from_config(raw, codec == NalCodec::H265)
            .map_or_else(|_| Vec::new(), |(head, _)| head),
        _ => raw.to_vec(),
    }
}

/// What parameter sets come from. The SEI messages of a unit are of its picture, those of a head
/// of the stream.
#[derive(Clone, Copy)]
enum Source {
    Head,
    Unit,
}

fn nal(codec: NalCodec, raw: &[u8], from: Source) -> Result<Vec<u8>, HeadError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    match table_of(codec, raw, from)?.record() {
        Err(ConfigError::NoSps) => Ok(Vec::new()),
        other => other.map_err(HeadError::ParamSets),
    }
}

/// [`run_head_over`] for a codec head, in Annex B or as a record.
pub fn run_head_over_buffer(family: &str, rec: &[u8], bytes: &[u8]) -> Vec<u8> {
    let Some(codec) = nal_codec(family) else {
        return run_head(family, bytes);
    };
    match table_of(codec, bytes, Source::Head) {
        Ok(sets) => over_record(sets, codec, rec),
        Err(_) => Vec::new(),
    }
}

fn table_of(codec: NalCodec, raw: &[u8], from: Source) -> Result<ParamSets, HeadError> {
    let mut sets = ParamSets::new(codec);
    let mut hold = |nal: &[u8]| match from {
        Source::Head => sets.put_of_head(nal, Put::Replace),
        Source::Unit => sets.put(nal, Put::Replace),
    };
    match raw.first() {
        None => {}
        Some(&NAL_RECORD_VERSION) => {
            let mut put = Ok(());
            let whole = each_set(codec, raw, |set| {
                if put.is_ok() {
                    put = hold(set);
                }
            });
            whole.ok_or(HeadError::Record)?;
            put.map_err(HeadError::ParamSets)?;
        }
        Some(_) => {
            for (start, end) in config::nal_ranges(raw) {
                hold(&raw[start..end]).map_err(HeadError::ParamSets)?;
            }
        }
    }
    Ok(sets)
}

/// The highest TemporalId any SPS of the hvcC `head` states, `None` where one states none.
pub fn hvcc_top_layer(head: &[u8]) -> Option<u8> {
    let mut top = None;
    let mut known = true;
    each_set(NalCodec::H265, head, |set| {
        if is_sps(NalCodec::H265, set) {
            match hevc_sub_layers(set) {
                Some(sub) => top = Some(top.map_or(sub, |top: u8| top.max(sub))),
                None => known = false,
            }
        }
    })?;
    top.filter(|_| known)
}

const AV1C_MARKER: u8 = 0x81;
const NAL_RECORD_VERSION: u8 = 1;
const VORBIS_FRAMING_BIT: u8 = 1;
const OPUS_SILENT: u8 = 255;

fn av1(raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    let Some((rec, framed)) = raw.split_first_chunk::<4>() else {
        return match raw.is_empty() {
            true => Ok(Vec::new()),
            false => Err(HeadError::Av1),
        };
    };
    if rec[0] != AV1C_MARKER || !obus_framed(framed) {
        return Err(HeadError::Av1);
    }
    let mut out = match config::av1c(framed) {
        Ok((config, _)) => config,
        Err(ConfigError::NoSequenceHeader) => vec![rec[0], rec[1], rec[2], 0],
        Err(_) => return Err(HeadError::Av1),
    };
    let mut at = 0;
    while let Ok((obu, len)) = next_obu(&framed[at..]) {
        if obu.obu_type == OBU_METADATA {
            out.extend_from_slice(&framed[at..at + len]);
        }
        at += len;
    }
    Ok(out)
}

/// Whether an av1C may hold the OBUs of `data`, each with its size field (AV1 in ISOBMFF 2.3.3).
fn obus_framed(data: &[u8]) -> bool {
    obus(data).all(|obu| obu.is_ok_and(|o| o.has_size && !o.forbidden))
}

fn opus(raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    let head = raw
        .get(..19)
        .filter(|head| head.starts_with(b"OpusHead") && head[8] >> 4 == 0 && head[9] > 0)
        .ok_or(HeadError::Opus)?;
    let (channels, family) = (usize::from(head[9]), head[18]);
    let mut out = head.to_vec();
    out[8] = 1;
    let table_len = match (family, raw.get(19..21)) {
        (0, _) if channels <= 2 => return Ok(out),
        (0, _) => return Err(HeadError::Opus),
        (1, _) if channels > 8 => return Err(HeadError::Opus),
        (3, Some(&[streams, coupled])) => {
            2 + 2 * channels * (usize::from(streams) + usize::from(coupled))
        }
        _ => 2 + channels,
    };
    let table = raw.get(19..19 + table_len).ok_or(HeadError::Opus)?;
    let (streams, coupled) = (usize::from(table[0]), usize::from(table[1]));
    let decoded = streams + coupled;
    let mapped = |index: &u8| *index == OPUS_SILENT || usize::from(*index) < decoded;
    if streams == 0
        || coupled > streams
        || decoded > 255
        || (family != 3 && !table[2..].iter().all(mapped))
    {
        return Err(HeadError::Opus);
    }
    out.extend_from_slice(table);
    Ok(out)
}

fn vorbis(raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    let [id, comment, setup] = unlace3(raw).ok_or(HeadError::Vorbis)?;
    let kind = |packet: &[u8], packet_type: u8| {
        packet.len() > 7 && packet[0] == packet_type && &packet[1..7] == b"vorbis"
    };
    let whole = kind(id, 1) && kind(comment, 3) && vorbis_id_whole(id);
    if !(whole && vorbis::setup_whole(setup, id[11], id[28] >> 4)) {
        return Err(HeadError::Vorbis);
    }
    let vendor = comment
        .get(7..11)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
        .and_then(|len| comment.get(11..11usize.checked_add(len)?))
        .unwrap_or_default();
    let mut tags = Vec::with_capacity(16 + vendor.len());
    tags.extend_from_slice(b"\x03vorbis");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes());
    tags.push(VORBIS_FRAMING_BIT);
    let mut out = Vec::with_capacity(8 + id.len() + tags.len() + setup.len());
    out.push(2);
    for len in [id.len(), tags.len()] {
        out.extend(std::iter::repeat_n(255u8, len / 255));
        out.push((len % 255) as u8);
    }
    for packet in [id, &tags, setup] {
        out.extend_from_slice(packet);
    }
    Ok(out)
}

fn vorbis_id_whole(id: &[u8]) -> bool {
    let Some(fields) = id.get(7..30) else {
        return false;
    };
    let version = u32::from_le_bytes([fields[0], fields[1], fields[2], fields[3]]);
    let rate = u32::from_le_bytes([fields[5], fields[6], fields[7], fields[8]]);
    let (short_block, long_block) = (fields[21] & 0x0F, fields[21] >> 4);
    version == 0
        && fields[4] > 0
        && rate > 0
        && (6..=13).contains(&short_block)
        && (short_block..=13).contains(&long_block)
        && fields[22] & VORBIS_FRAMING_BIT != 0
}

fn unlace3(raw: &[u8]) -> Option<[&[u8]; 3]> {
    let (&count, mut rest) = raw.split_first()?;
    if count != 2 {
        return None;
    }
    let mut lens = [0usize; 2];
    for len in &mut lens {
        loop {
            let (&byte, tail) = rest.split_first()?;
            rest = tail;
            *len += usize::from(byte);
            if byte < 255 {
                break;
            }
        }
    }
    let (first, rest) = rest.split_at_checked(lens[0])?;
    let (second, third) = rest.split_at_checked(lens[1])?;
    Some([first, second, third])
}

fn flac(raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    let info = if raw.len() == STREAMINFO_LEN {
        raw
    } else {
        let native = match raw.strip_prefix(b"\x7fFLAC") {
            Some(bytes) => bytes.get(4..).ok_or(HeadError::Flac)?,
            None => raw,
        };
        let block = native.strip_prefix(b"fLaC").ok_or(HeadError::Flac)?;
        let head = block.get(..4).ok_or(HeadError::Flac)?;
        if head[0] & 0x7F != 0 || head[1..] != [0, 0, STREAMINFO_LEN as u8] {
            return Err(HeadError::Flac);
        }
        &block[4..]
    };
    let body = info.first_chunk::<STREAMINFO_LEN>().ok_or(HeadError::Flac)?;
    flac::stream_info(body)
        .filter(|s| s.min_block >= 16 && s.max_block >= s.min_block)
        .map(|_| flac::codec_head(body))
        .ok_or(HeadError::Flac)
}

fn aac(raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    match raw {
        [_, _, ..] if aac::config_whole(raw) => Ok(raw.to_vec()),
        _ => Err(HeadError::Aac),
    }
}

fn alac(raw: &[u8]) -> Result<Vec<u8>, HeadError> {
    const CONFIG: usize = 24;
    // what FFmpeg's decoder opens
    const FRAME_LENGTH_MAX: u32 = 4096 * 4096;
    const CHANNELS_MAX: u8 = 8;
    let config = match raw {
        [_, _, _, _, b'a', b'l', b'a', b'c', ..] if raw.len() >= 12 + CONFIG => {
            &raw[12..12 + CONFIG]
        }
        _ if raw.len() >= CONFIG => &raw[..CONFIG],
        _ => return Err(HeadError::Alac),
    };
    let frame_length = u32::from_be_bytes([config[0], config[1], config[2], config[3]]);
    let decodes = (1..=FRAME_LENGTH_MAX).contains(&frame_length)
        && matches!(config[5], 16 | 20 | 24 | 32)
        && (1..=CHANNELS_MAX).contains(&config[9]);
    if !decodes {
        return Err(HeadError::Alac);
    }
    Ok(config.to_vec())
}

/// The bytes of an AV1 temporal delimiter ahead of anything else in `unit`.
pub fn leading_delimiter_len(family: &str, unit: &[u8]) -> usize {
    match family {
        "av1" => match config::leading_temporal_delimiter(unit) {
            len if len < unit.len() => len,
            _ => 0,
        },
        _ => 0,
    }
}

#[cfg(test)]
mod tests;
