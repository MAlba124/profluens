//! Sample entry parsing (`stsd`, ISO/IEC 14496-12 8.5.2) and the four-CC to family map.
//! A malformed config record degrades to an empty head, never an error.

// Cold path, once per stream at preroll.
#![allow(clippy::disallowed_methods)]

use crate::mp4::boxes::{self, BoxError, BoxHeader};
use profluens_video::color::{
    ChromaSite, ContentLight, Mastering, Matrix, Primaries, Range, StreamColor, TransferFn,
};
use profluens_video::dovi::DoviConfig;

pub(crate) use crate::mkv::Reframer;
use profluens_codec_parsers::flac::StreamInfo;
use profluens_codec_parsers::record::nal_head_from_config;

/// Uncompressed audio, `sample` as `audio/raw` names it and `frame` the bytes of one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pcm {
    pub sample: &'static str,
    pub frame: u32,
}

/// A packet of sound, the frames it decodes to and its octets, 0 for unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Packet {
    pub frames: u32,
    pub octets: u32,
}

#[derive(Clone, Debug)]
pub struct SampleEntry {
    pub kind: boxes::FourCc,
    pub family: &'static str,
    pub width: u32,
    pub height: u32,
    /// The pixel aspect ratio by the `pasp` (12.1.4), else by the headers of the track and the
    /// movie, 0 to 0 where none states one.
    pub par: (u32, u32),
    pub sample_rate: u32,
    pub channels: u32,
    pub codec_head: Vec<u8>,
    /// The raw codec configuration record, the Matroska CodecPrivate on remux (RFC 9559 12).
    /// `avcC`/`hvcC` body, or the esds DecoderSpecificInfo for AAC and MPEG Visual. Kept even if
    /// unparseable.
    pub config_record: Vec<u8>,
    pub reframer: Reframer,
    pub colour: StreamColor,
    pub pcm: Option<Pcm>,
    /// A packet as a sound entry of a QuickTime file states it, or as its codec fixes it. Says
    /// nothing of an entry that is not of sound.
    pub packet: Packet,
    /// Bits a second the entry states, its `btrt` avgBitrate (8.5.2.2), else the esds
    /// DecoderConfigDescriptor's (ISO/IEC 14496-1 7.2.6.6). 0 where neither does.
    pub avg_bitrate: u32,
    /// Bits a sample of an audio entry, a PCM entry's depth, FLAC's or ALAC's from its config,
    /// else the AudioSampleEntry samplesize (12.2.3), 16 for most coded audio. A video entry's by
    /// its `vpcC`, 0 without one.
    pub bit_depth: u32,
    /// What a `vpcC` states, 1 for 4:2:0, 2 for 4:2:2, 3 for 4:4:4.
    pub chroma_format_idc: Option<u8>,
}

pub fn family_for(kind: boxes::FourCc) -> &'static str {
    match &kind {
        b"avc1" | b"avc2" | b"avc3" | b"avc4" => "h264/annexb",
        // Video for Windows codes behind a `strf`. Not any case of all of them, `mp4s` is no video.
        b"H264" | b"h264" | b"X264" | b"x264" => "h264/annexb",
        b"hvc1" | b"hev1" => "h265/annexb",
        b"vp08" => "vp8",
        b"vp09" => "vp9",
        b"av01" => "av1",
        // Dolby Vision entries as FFmpeg `libavformat/isom.c` maps them. The base layer decodes
        // as the plain codec.
        b"dvh1" | b"dvhe" => "h265/annexb",
        b"dva1" | b"dvav" => "h264/annexb",
        b"dav1" => "av1",
        b"Opus" => "opus",
        // ETSI TS 102 366 Annex F, Nero's and the wave format tag 0x2000.
        b"ac-3" | b"sac3" | b"ms\x20\x00" => "ac3",
        b"ec-3" => "eac3",
        // ETSI TS 102 114 Annex E and the wave format tag 0x2001.
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" | b"DTS " | b"ms\x20\x01" => "dts",
        b"mlpa" => "truehd",
        // Promoted to `aac` once the esds yields an AudioSpecificConfig.
        b"mp4a" => "bytes",
        // Promoted by the esds objectTypeIndication.
        b"mp4v" => "bytes",
        // Promoted once its `glbl` yields the headers.
        b"msVo" => "bytes",
        // QuickTime entries as FFmpeg `libavformat/isom_tags.c` and `riff.c` map them.
        b"DIVX" | b"divx" | b"XVID" | b"xvid" | b"DX50" | b"FMP4" | b"3IV2" => "mpeg4/asp",
        b"m1v " | b"m1v1" | b"mpeg" | b"mp1v" => "mpeg1",
        b"m2v1" | b"mp2v" | b"AVmp" => "mpeg2",
        // HDV, IMX and XDCAM
        [b'h', b'd', b'v', b'1'..=b'9' | b'a'] => "mpeg2",
        [b'm', b'x', b'3'..=b'5', b'n' | b'p'] => "mpeg2",
        [b'x', b'd', b'v', b'1'..=b'9' | b'a'..=b'f'] => "mpeg2",
        [b'x', b'd', b'5', b'1' | b'4' | b'5' | b'9' | b'a'..=b'f'] => "mpeg2",
        b"xdhd" | b"xdh2" => "mpeg2",
        b"fLaC" => "flac",
        // The decoder reads the layer off each frame.
        b".mp1" | b".mp2" | b".mp3" | b"mp3 " | b"ms\x00\x50" | b"ms\x00\x55" => "mp3",
        b"alac" => "alac",
        // QTFF uncompressed sound and ISO/IEC 23003-5, back to `bytes` where no sample format fits.
        b"twos" | b"sowt" | b"raw " | b"NONE" | b"in24" | b"42ni" | b"in32" | b"23ni" | b"fl32"
        | b"fl64" | b"lpcm" | b"ipcm" | b"fpcm" => "audio/raw",
        // 3GPP TS 26.245, the QuickTime text it is made after and ISO/IEC 14496-30.
        b"tx3g" | b"text" => "subtitle/srt",
        b"wvtt" => "subtitle/vtt",
        b"stpp" => "subtitle/ttml",
        _ => "bytes",
    }
}

pub const MAX_CUES: usize = 16;

/// The cues of one text sample as ranges of `sample` into `out`, and how many, a `tx3g` cue's
/// text, a `wvtt` cue's `vttc` body for [`vtt_cue`]. A sample that does not hold together puts
/// out what came before the break.
pub fn text_cues(
    kind: boxes::FourCc,
    sample: &[u8],
    out: &mut [core::ops::Range<usize>; MAX_CUES],
) -> usize {
    match &kind {
        b"tx3g" | b"text" => {
            let Some(&[a, b]) = sample.get(..2) else {
                return 0;
            };
            let len = usize::from(u16::from_be_bytes([a, b]));
            if len == 0 || 2 + len > sample.len() {
                return 0;
            }
            out[0] = 2..2 + len;
            1
        }
        b"wvtt" => {
            let (mut at, mut n) = (0usize, 0usize);
            while at + 8 <= sample.len() && n < MAX_CUES {
                let Ok(h) = boxes::read_box_header(sample, at) else {
                    break;
                };
                if &h.kind == b"vttc"
                    && let Ok(Some(payl)) =
                        boxes::find_child(h.body(sample), boxes::fourcc(b"payl"))
                    && payl.end > payl.body_start
                {
                    out[n] = h.body_start..h.end;
                    n += 1;
                }
                at = h.end;
            }
            n
        }
        _ => 0,
    }
}

/// A `vttc` body (ISO/IEC 14496-30 7.4) as the WebVTT cue every `subtitle/vtt` buffer holds,
/// WebM's `D_WEBVTT` block form, the `iden` text, a line feed, the `sttg` text, a line feed,
/// the `payl` text. A missing box is empty text.
pub fn vtt_cue(vttc: &[u8], out: &mut Vec<u8>) {
    let child = |k: &[u8; 4]| match boxes::find_child(vttc, boxes::fourcc(k)) {
        Ok(Some(h)) => h.body(vttc),
        _ => &[],
    };
    let (id, settings, text) = (child(b"iden"), child(b"sttg"), child(b"payl"));
    out.clear();
    out.reserve(id.len() + settings.len() + text.len() + 2);
    out.extend_from_slice(id);
    out.push(b'\n');
    out.extend_from_slice(settings);
    out.push(b'\n');
    out.extend_from_slice(text);
}

pub fn is_video_family(family: &str) -> bool {
    matches!(
        family,
        "vp8" | "vp9" | "av1" | "h264/annexb" | "h265/annexb" | "mpeg4/asp" | "mpeg2" | "mpeg1"
    )
}

/// `avc3`/`hev1` also length-prefix their NALs, only their parameter sets are in band.
pub(crate) fn is_nal_entry(kind: &boxes::FourCc) -> bool {
    matches!(
        kind,
        b"avc1"
            | b"avc2"
            | b"avc3"
            | b"avc4"
            | b"H264"
            | b"h264"
            | b"X264"
            | b"x264"
            | b"hvc1"
            | b"hev1"
            | b"dvh1"
            | b"dvhe"
            | b"dva1"
            | b"dvav"
    )
}

pub(crate) fn is_hevc_entry(kind: &boxes::FourCc) -> bool {
    matches!(kind, b"hvc1" | b"hev1" | b"dvh1" | b"dvhe")
}

/// Parse the first sample entry of an `stsd` payload (8.5.2).
pub fn parse_stsd(body: &[u8]) -> Result<SampleEntry, BoxError> {
    parse_stsd_at(body, 0)
}

/// [`parse_stsd`] of a track whose `mdhd` states `timescale`, 0 for unknown.
pub(crate) fn parse_stsd_at(body: &[u8], timescale: u32) -> Result<SampleEntry, BoxError> {
    if body.len() < 8 {
        return Err(BoxError::Truncated("stsd header"));
    }
    let entry_count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
    if entry_count == 0 {
        return Err(BoxError::Malformed("stsd with no sample entries"));
    }
    let entries = &body[8..];
    let h = boxes::read_box_header(entries, 0)?;
    parse_sample_entry(&h, entries, Within { version: body[0], timescale })
}

/// The most entries of one `stsd` read.
pub(crate) const MAX_ENTRIES: usize = 1024;

/// The longest codec head a track of several entries is followed with, real ones take some hundred
/// bytes. Each change sends one again, which a small file could name for every sample.
const MAX_TURNED: usize = 16 << 10;

/// The sample entries the chunks of a track name (8.7.4).
pub(crate) struct Described {
    /// Each entry in the order the chunks first name it, never empty.
    pub(crate) entries: Vec<SampleEntry>,
    /// The place in `entries` of each `stsc` row's, empty where all are the first.
    pub(crate) rows: Vec<u16>,
}

/// What is known of an entry of an `stsd` as its chunks are gone through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Known {
    New,
    /// Its place among those named.
    At(u16),
    /// It does not parse.
    Bad,
}

/// Whether a pad tells and decodes samples of either entry the same, whatever else the two state,
/// a data reference, a pixel aspect ratio, a bitrate or a compressor's name.
fn alike(one: &SampleEntry, other: &SampleEntry) -> bool {
    one.kind == other.kind
        && one.codec_head == other.codec_head
        && one.config_record == other.config_record
        && (one.family, one.width, one.height) == (other.family, other.width, other.height)
        && (one.sample_rate, one.channels, one.pcm)
            == (other.sample_rate, other.channels, other.pcm)
        && (one.reframer, one.colour) == (other.reframer, other.colour)
}

/// The entries of the `stsd` payload `body` that rows of the `stsc` payload `stsc` with samples
/// name, the first entry where there are none. A row that names an entry there is none of, one
/// that does not parse or one past [`MAX_ENTRIES`] keeps the entry of the row before. One with a
/// head past [`MAX_TURNED`] leaves all rows to the first. Nor is one read that is `away`, whose
/// samples are left out.
pub(crate) fn described(
    body: &[u8],
    stsc: Option<&[u8]>,
    timescale: u32,
    away: &[bool],
) -> Result<Described, BoxError> {
    let word = |bytes: &[u8]| bytes.first_chunk().map_or(0, |bytes| u32::from_be_bytes(*bytes));
    let count = word(body.get(4..).unwrap_or_default());
    let rows = stsc.and_then(|stsc| {
        let rows = stsc.get(8..)?.as_chunks::<12>().0;
        rows.get(..word(&stsc[4..]) as usize)
    });
    let rows = rows.unwrap_or_default();
    let named = |row: &[u8; 12]| word(&row[8..]);
    if count < 2 || rows.iter().all(|row| named(row) == 1) {
        return Ok(Described { entries: vec![parse_stsd_at(body, timescale)?], rows: Vec::new() });
    }
    let data = &body[8..];
    let (mut boxes, mut at) = (Vec::new(), 0usize);
    while boxes.len() < MAX_ENTRIES.min(count as usize)
        && let Ok(entry) = boxes::read_box_header(data, at)
    {
        at = entry.end;
        boxes.push((entry, Known::New));
    }
    let within = Within { version: body[0], timescale };
    let mut entries: Vec<SampleEntry> = Vec::new();
    let (mut slots, mut slot) = (Vec::with_capacity(rows.len()), 0u16);
    for row in rows {
        let index = (named(row) as usize).checked_sub(1);
        let here = index.is_none_or(|index| away.get(index) != Some(&true));
        let samples = word(&row[4..]) > 0 && here;
        if let Some((entry, known)) = index.and_then(|index| boxes.get_mut(index))
            && samples
        {
            if *known == Known::New {
                *known = match parse_sample_entry(entry, data, within) {
                    Ok(parsed) => {
                        let last = entries.get(usize::from(slot));
                        if !last.is_some_and(|last| alike(last, &parsed)) {
                            slot = entries.len() as u16;
                            entries.push(parsed);
                        }
                        Known::At(slot)
                    }
                    Err(_) => Known::Bad,
                };
            }
            if let Known::At(at) = *known {
                slot = at;
            }
        }
        slots.push(slot);
    }
    if entries.is_empty() {
        entries.push(parse_stsd_at(body, timescale)?);
    }
    let heavy =
        |entry: &SampleEntry| entry.codec_head.len().max(entry.config_record.len()) > MAX_TURNED;
    if entries.iter().any(heavy) {
        entries.truncate(1);
    }
    if entries.len() == 1 {
        slots.clear();
    }
    Ok(Described { entries, rows: slots })
}

/// What lies around a sample entry and bears on how it is read.
#[derive(Clone, Copy)]
struct Within {
    /// The version of the `stsd`.
    version: u8,
    /// The `mdhd` timescale of the track, 0 for unknown.
    timescale: u32,
}

fn parse_sample_entry(h: &BoxHeader, data: &[u8], within: Within) -> Result<SampleEntry, BoxError> {
    let kind = h.kind;
    let family = family_for(kind);
    let payload = h.body(data);
    let mut entry = SampleEntry {
        kind,
        family,
        width: 0,
        height: 0,
        par: (0, 0),
        sample_rate: 0,
        channels: 0,
        codec_head: Vec::new(),
        config_record: Vec::new(),
        reframer: Reframer::Passthrough,
        colour: StreamColor::default(),
        pcm: None,
        packet: packet_of(kind, payload, within.version),
        avg_bitrate: 0,
        bit_depth: 0,
        chroma_format_idc: None,
    };
    if is_nal_entry(&kind) || matches!(&kind, b"vp09" | b"av01" | b"dav1") {
        parse_visual_entry(payload, &mut entry)?;
    } else if is_video_family(family) || &kind == b"mp4v" {
        // A broken entry is bytes, as an unknown entry is.
        if parse_visual_entry(payload, &mut entry).is_err() {
            entry.family = "bytes";
        }
    } else if matches!(family, "audio/raw" | "dts" | "truehd") || &kind == b"msVo" {
        // A broken one leaves its track as bytes, as an unknown entry does.
        if parse_audio_entry(payload, &mut entry, within).is_err() {
            entry.family = "bytes";
        }
    } else if matches!(family, "opus" | "ac3" | "eac3" | "flac" | "mp3" | "alac")
        || &kind == b"mp4a"
    {
        parse_audio_entry(payload, &mut entry, within)?;
    }
    Ok(entry)
}

/// The packet of the sound entry `payload` of an `stsd` of version `stsd`. The codecs older than
/// the version 1 description fix theirs, FFmpeg `mov_parse_stsd_audio`, others state it (QTFF
/// Sound Sample Description Version 1 and 2).
fn packet_of(kind: boxes::FourCc, payload: &[u8], stsd: u8) -> Packet {
    let half = |at: usize| payload.get(at..at + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
    let word = |at: usize| {
        let word = payload.get(at..at + 4).and_then(|b| b.try_into().ok());
        word.map_or(0, u32::from_be_bytes)
    };
    let version = half(8);
    let channels = if version == 2 { word(40) } else { u32::from(half(16)) };
    let (frames, octets) = match version {
        1 if stsd == 0 => (word(28), word(36)),
        2 => (word(60), word(56)),
        _ => (0, 0),
    };
    let (frames, octets) = match &kind {
        b"MAC3" => (6, channels.saturating_mul(2)),
        b"MAC6" => (6, channels),
        b"ima4" => (64, channels.saturating_mul(34)),
        b"ulaw" | b"alaw" => (1, channels),
        b"agsm" => (160, 33),
        b"Qclp" | b"Qclq" | b"sqcp" => (160, if octets == 0 { 35 } else { octets }),
        _ => (frames, octets),
    };
    Packet { frames, octets }
}

fn parse_visual_entry(payload: &[u8], entry: &mut SampleEntry) -> Result<(), BoxError> {
    const WIDTH_OFF: usize = 24;
    // The fixed VisualSampleEntry fields run to 78 (12.1.3).
    const CHILDREN_OFF: usize = 78;
    if payload.len() < CHILDREN_OFF {
        return Err(BoxError::Truncated("VisualSampleEntry fixed fields"));
    }
    entry.width = u16::from_be_bytes([payload[WIDTH_OFF], payload[WIDTH_OFF + 1]]) as u32;
    entry.height = u16::from_be_bytes([payload[WIDTH_OFF + 2], payload[WIDTH_OFF + 3]]) as u32;

    let children = &payload[CHILDREN_OFF..];
    if is_nal_entry(&entry.kind) {
        let is_hevc = is_hevc_entry(&entry.kind);
        let cfg_type: &[u8; 4] = if is_hevc { b"hvcC" } else { b"avcC" };
        let record = boxes::find_child(children, boxes::fourcc(cfg_type))?;
        // a record states version 1 first, headers behind start codes do not
        let behind = || strf_extra(children).filter(|extra| !is_hevc && extra.first() == Some(&1));
        match record.map(|cfg| cfg.body(children)).or_else(behind) {
            Some(cfg) => {
                entry.config_record = cfg.to_vec();
                match nal_head_from_config(cfg, is_hevc) {
                    Ok((head, length_size)) => {
                        entry.codec_head = head;
                        entry.reframer = Reframer::Nal { length_size };
                    }
                    // A broken config record must not kill the demuxer. The decoder resyncs in
                    // band.
                    Err(_) if cfg.is_empty() => entry.reframer = Reframer::Untold,
                    Err(_) => entry.reframer = Reframer::Nal { length_size: 4 },
                }
            }
            // no record, lengthSizeMinusOne is almost always 3 (ISO/IEC 14496-15 5.2.4.1.1).
            None => entry.reframer = Reframer::Untold,
        }
    }
    // The av1C record is kept for the player's bit depth and as `V_AV1` CodecPrivate.
    if matches!(&entry.kind, b"av01" | b"dav1")
        && let Some(cfg) = boxes::find_child(children, boxes::fourcc(b"av1C"))?
    {
        entry.config_record = cfg.body(children).to_vec();
    }
    entry.colour = visual_colour(children);
    if let Some(bits) = child_body(children, b"vpcC").and_then(vpcc_bits) {
        entry.bit_depth = u32::from(bits >> 4);
        // 0 and 1 are 4:2:0 by where the samples lie
        entry.chroma_format_idc = Some(bits >> 1 & 0x07).filter(|c| *c <= 3).map(|c| c.max(1));
    }
    if &entry.kind == b"mp4v" || entry.family == "mpeg4/asp" {
        mp4v_esds(children, entry);
    }
    if entry.family == "mpeg4/asp" && entry.codec_head.is_empty() {
        let head = child_body(children, b"glbl").or_else(|| strf_extra(children));
        entry.codec_head = head.unwrap_or_default().to_vec();
        entry.config_record = entry.codec_head.clone();
    }
    entry.avg_bitrate = btrt_avg(children).unwrap_or(entry.avg_bitrate);
    entry.par = pasp(children).unwrap_or((0, 0));
    Ok(())
}

/// The codec's own octets behind the BITMAPINFOHEADER of a `strf`, FFmpeg `mov_read_strf`.
fn strf_extra(children: &[u8]) -> Option<&[u8]> {
    const BITMAPINFOHEADER: usize = 40;
    child_body(children, b"strf")?.get(BITMAPINFOHEADER..).filter(|extra| !extra.is_empty())
}

/// The hSpacing and vSpacing of a `pasp` among `children` (12.1.4), None without one or with a 0.
fn pasp(children: &[u8]) -> Option<(u32, u32)> {
    let b = boxes::find_child(children, boxes::fourcc(b"pasp")).ok().flatten()?;
    let b = b.body(children).get(..8)?;
    let (h, v) = (
        u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
    );
    (h != 0 && v != 0).then_some((h, v))
}

/// The avgBitrate of a `btrt` among `children` (8.5.2.2), None without one or for 0.
fn btrt_avg(children: &[u8]) -> Option<u32> {
    let btrt = boxes::find_child(children, boxes::fourcc(b"btrt")).ok().flatten()?;
    let b = btrt.body(children).get(8..12)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]])).filter(|&v| v != 0)
}

/// Promotes `mp4v` by its esds objectTypeIndication (ISO/IEC 14496-1 7.2.6.6 Table 5, FFmpeg
/// `libavformat/isom.c`). The DecoderSpecificInfo, the VOS and VOL headers for MPEG-4 Visual,
/// leads in band and is the CodecPrivate on remux. Samples are plain elementary frames.
fn mp4v_esds(children: &[u8], entry: &mut SampleEntry) {
    let Some(esds) = boxes::find_child(children, boxes::fourcc(b"esds")).ok().flatten() else {
        return;
    };
    let Some((oti, dsi, avg)) = parse_esds(esds.body(children)) else { return };
    entry.avg_bitrate = avg;
    entry.family = match oti {
        0x20 => "mpeg4/asp",
        0x60..=0x65 => "mpeg2",
        0x6A => "mpeg1",
        // The MP4 registration authority's, no DecoderSpecificInfo leads VP9.
        0xB1 => {
            entry.family = "vp9";
            return;
        }
        _ => return,
    };
    entry.config_record = dsi.clone();
    entry.codec_head = dsi;
}

/// The sample format, byte order and frame size of an uncompressed sound entry. QTFF fixes the
/// depth by the four-cc (`in24`, `fl32`), `twos` and `sowt` by the v0 depth, `enda` in `wave`
/// flips to little-endian, `lpcm` states all in its v2 fields and ISO/IEC 23003-5 in `pcmC`.
fn pcm_entry<'a>(
    payload: &[u8],
    version: u16,
    entry: &mut SampleEntry,
    child: impl Fn(&[u8; 4]) -> Option<&'a [u8]>,
) {
    let be32 =
        |o: usize| payload.get(o..o + 4).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
    let little = || {
        let wave = child(b"wave")?;
        let enda = boxes::find_child(wave, boxes::fourcc(b"enda")).ok().flatten()?;
        Some(enda.body(wave).iter().any(|&b| b != 0))
    };
    let le = || little().unwrap_or(false);
    // The v0 samplesize, or the v2 constBitsPerChannel.
    let depth = entry.bit_depth;
    // Bits, float, little-endian, signed.
    let shape = match &entry.kind {
        // of 16 bits no offset binary, FFmpeg `mov_parse_stsd_audio`
        b"raw " | b"NONE" if depth == 16 => Some((depth, false, false, true)),
        b"raw " | b"NONE" => Some((depth, false, true, false)),
        b"twos" => Some((depth, false, false, true)),
        b"sowt" => Some((depth, false, true, true)),
        b"in24" => Some((24, false, le(), true)),
        b"42ni" => Some((24, false, true, true)),
        b"in32" => Some((32, false, le(), true)),
        b"23ni" => Some((32, false, true, true)),
        b"fl32" => Some((32, true, le(), true)),
        b"fl64" => Some((64, true, le(), true)),
        // Rate and channels come from the v2 fields in `qt_v2_fields`.
        b"lpcm" if version == 2 => {
            let flags = be32(52).unwrap_or(0);
            Some((be32(48).unwrap_or(0), flags & 1 != 0, flags & 2 == 0, flags & 4 != 0))
        }
        b"ipcm" | b"fpcm" => child(b"pcmC")
            .and_then(|c| c.get(4..6))
            .map(|f| (u32::from(f[1]), &entry.kind == b"fpcm", f[0] & 1 != 0, true)),
        _ => None,
    };
    let Some((bits, float, le, signed)) = shape else { return };
    entry.bit_depth = bits;
    let order = |width: u8| if le { Reframer::Passthrough } else { Reframer::Swap { width } };
    let (sample, reframer) = match (bits, float, signed) {
        (8, false, false) => ("u8", Reframer::Passthrough),
        (8, false, true) => ("u8", Reframer::Flip { width: 1, big: false }),
        (16, false, false) => ("s16", Reframer::Flip { width: 2, big: !le }),
        (24, false, false) => ("s24", Reframer::Flip { width: 3, big: !le }),
        (32, false, false) => ("s32", Reframer::Flip { width: 4, big: !le }),
        (16, false, true) => ("s16", order(2)),
        (24, false, true) => ("s24", order(3)),
        (32, false, true) => ("s32", order(4)),
        (32, true, _) => ("f32", order(4)),
        (64, true, _) => ("f32", Reframer::Narrow { big: !le }),
        _ => return,
    };
    let most = u32::from(profluens_audio::MAX_CHANNELS);
    if entry.channels == 0 || entry.channels > most || entry.sample_rate == 0 {
        return;
    }
    // Bits is 8 to 64 here and channels at most MAX_CHANNELS, the product cannot overflow.
    let Some(frame) = entry.channels.checked_mul(bits).map(|b| b / 8).filter(|&f| f != 0) else {
        return;
    };
    entry.reframer = reframer;
    entry.pcm = Some(Pcm { sample, frame });
}

/// The colour a visual sample entry's `colr` (12.1.5), `mdcv` and `clli` boxes state.
/// A missing or broken box states nothing.
pub fn visual_colour(children: &[u8]) -> StreamColor {
    let mut c = StreamColor::default();
    let child = |kind: &[u8; 4]| {
        boxes::find_child(children, boxes::fourcc(kind)).ok().flatten().map(|h| h.body(children))
    };
    // an ICC profile may stand in a `colr` of its own ahead of the one that names the colours
    let mut colours = None;
    let _ = boxes::for_each_child(children, |h| {
        let body = h.body(children);
        let names =
            h.kind == *b"colr" && body.len() >= 10 && matches!(&body[..4], b"nclx" | b"nclc");
        colours = colours.or(names.then_some(body));
        Ok(())
    });
    if let Some(b) = colours {
        let point = |o: usize| u8::try_from(u16::from_be_bytes([b[o], b[o + 1]])).ok();
        c.primaries = point(4).and_then(Primaries::from_h273);
        c.transfer = point(6).and_then(TransferFn::from_h273);
        c.matrix = point(8).and_then(Matrix::from_h273);
        if &b[..4] == b"nclx" {
            c.range = b.get(10).map(|f| if f & 0x80 != 0 { Range::Full } else { Range::Limited });
        }
    }
    if let Some(m) = child(b"mdcv").and_then(Mastering::from_st2086) {
        c.hdr.mastering = m;
    }
    if let Some(l) = child(b"clli").and_then(ContentLight::from_cta861) {
        c.hdr.light = l;
    }
    // FFmpeg `libavformat/mov.c` `mov_read_dvcc_dvvc`.
    c.dovi = [b"dvcC", b"dvvC", b"dvwC"]
        .into_iter()
        .find_map(&child)
        .and_then(|b| DoviConfig::from_record(b).ok());
    // A `colr` wins over a `vpcC`.
    if let Some((b, bits)) = child(b"vpcC").and_then(|b| Some((b, vpcc_bits(b)?))) {
        c.chroma = c.chroma.or(match bits >> 1 & 0x07 {
            0 => Some(ChromaSite::Left),
            1 => Some(ChromaSite::TopLeft),
            _ => None,
        });
        c.range = c.range.or(Some(Range::from_flag(bits & 1 == 1)));
        c.primaries = c.primaries.or(Primaries::from_h273(b[7]));
        c.transfer = c.transfer.or(TransferFn::from_h273(b[8]));
        c.matrix = c.matrix.or(Matrix::from_h273(b[9]));
    }
    // AV1 ISOBMFF binding 2.3.3, the third byte ends in chroma_sample_position.
    if let Some(b) = child(b"av1C").filter(|b| b.len() >= 3) {
        c.chroma = c.chroma.or(ChromaSite::from_av1(u32::from(b[2] & 0x03)));
    }
    c
}

/// The octet of bitDepth, chromaSubsampling and videoFullRangeFlag of a `vpcC` of version 1, long
/// enough for its colour (VP Codec ISO Media File Format Binding 2.3.3).
fn vpcc_bits(body: &[u8]) -> Option<u8> {
    (body.len() >= 10 && body[0] == 1).then(|| body[6])
}

fn parse_audio_entry(
    payload: &[u8],
    entry: &mut SampleEntry,
    within: Within,
) -> Result<(), BoxError> {
    // Samplerate at octet 24 (12.2.3).
    const CHANNELS_OFF: usize = 16;
    const RATE_OFF: usize = 24;
    const CHILDREN_OFF: usize = 28;
    if payload.len() < RATE_OFF + 4 {
        return Err(BoxError::Truncated("AudioSampleEntry fixed fields"));
    }
    entry.channels = u16::from_be_bytes([payload[CHANNELS_OFF], payload[CHANNELS_OFF + 1]]) as u32;
    entry.sample_rate = u32::from_be_bytes([
        payload[RATE_OFF],
        payload[RATE_OFF + 1],
        payload[RATE_OFF + 2],
        payload[RATE_OFF + 3],
    ]) >> 16;

    // A QTFF SoundDescription (version at octet 8) inserts 16 (v1) or 36 (v2) octets
    // before the children, the version 1 of ISO/IEC 14496-12 12.2.3, in an stsd of version 1, none.
    let version = u16::from_be_bytes([payload[8], payload[9]]);
    entry.bit_depth = u32::from(u16::from_be_bytes([payload[18], payload[19]]));
    let children_off = match version {
        1 if within.version == 0 => CHILDREN_OFF + 16,
        2 => {
            qt_v2_fields(payload, entry);
            CHILDREN_OFF + 36
        }
        _ => CHILDREN_OFF,
    };
    // QTFF puts the codec atoms of a .mov entry (esds, alac, dac3) in its `wave`.
    let child = |kind: &[u8; 4]| {
        let children = payload.get(children_off..)?;
        child_body(children, kind).or_else(|| child_body(child_body(children, b"wave")?, kind))
    };
    if let Some(rate) = child(b"srat").and_then(srat_rate) {
        entry.sample_rate = rate;
    } else if entry.family == "audio/raw" {
        // 16.16 holds no rate past 65535, a writer without an srat leaves its low 16 bits or 0
        let scale = within.timescale;
        let cut = entry.sample_rate == 0
            || (scale > u32::from(u16::MAX) && entry.sample_rate == scale & 0xFFFF);
        if cut && (1..MAX_RATE).contains(&scale) {
            entry.sample_rate = scale;
        }
    }
    match &entry.kind {
        b"fLaC" => {
            if let Some(head) = child(b"dfLa").and_then(flac_head) {
                if let Some(info) = StreamInfo::of_head(&head) {
                    entry.bit_depth = u32::from(info.bits);
                    if info.rate > 0 {
                        entry.sample_rate = info.rate;
                    }
                }
                entry.config_record = head.clone();
                entry.codec_head = head;
            }
        }
        _ if entry.family == "audio/raw" => {
            pcm_entry(payload, version, entry, child);
            if entry.pcm.is_none() {
                entry.family = "bytes";
            }
        }
        // The decoder takes the channel mapping and the output gain from it.
        b"Opus" => {
            if let Some(head) = child(b"dOps").and_then(crate::mp4::writer::opus_head_from_dops) {
                entry.config_record = head.clone();
                entry.codec_head = head;
            }
        }
        b"msVo" => vorbis_head(child(b"glbl").unwrap_or_default(), entry),
        b"mlpa" => {
            // its samplerate is no 16.16 but 32 bits whole
            entry.sample_rate = payload[RATE_OFF..]
                .first_chunk()
                .map_or(0, |rate| rate_in_range(f64::from(u32::from_be_bytes(*rate))));
            if let Some((rate, channels)) = child(b"dmlp").and_then(dmlp_format) {
                (entry.sample_rate, entry.channels) = (rate, channels);
            }
        }
        b"alac" => {
            if let Some(cookie) = child(b"alac").and_then(|b| b.get(4..)) {
                alac_cookie(cookie, entry);
            }
        }
        _ => {}
    }
    if &entry.kind == b"mp4a" {
        // A broken esds keeps the `bytes` fallback.
        if let Some((oti, asc, avg)) = child(b"esds").and_then(parse_esds) {
            entry.avg_bitrate = avg;
            // 14496-1 7.2.6.6 Table 8. 0x40 and 0x66-0x68 are AAC. 0x6B and 0x69
            // are MPEG audio with no DecoderSpecificInfo.
            match oti {
                0x40 if other_than_aac(&asc) => entry.config_record = asc,
                0x40 | 0x66 | 0x67 | 0x68 if !asc.is_empty() => {
                    entry.family = "aac";
                    entry.config_record = asc.clone();
                    entry.codec_head = asc;
                }
                // with no config the samples state it themselves, each behind an ADTS header
                0x40 | 0x66 | 0x67 | 0x68 => entry.family = "aac",
                0x69 | 0x6B => entry.family = "mp3",
                0xA5 => entry.family = "ac3",
                0xA6 => entry.family = "eac3",
                0xA9 => entry.family = "dts",
                0xDD => vorbis_head(&asc, entry),
                _ => {}
            }
        }
    }
    // muxers may state two channels for any layout, the codec's own record states it
    match entry.family {
        "aac" => {
            if let Some(asc) = profluens_codec_parsers::asc::parse(&entry.config_record) {
                entry.channels = asc.channels().unwrap_or(entry.channels);
                // SBR told in band alone leaves the entry's, unless 16.16 cannot hold the rate
                let past = asc.out_rate > u32::from(u16::MAX);
                if asc.sbr || entry.sample_rate == 0 || past {
                    entry.sample_rate = asc.out_rate;
                }
            }
        }
        "ac3" => entry.channels = child(b"dac3").and_then(dac3_channels).unwrap_or(entry.channels),
        "eac3" => entry.channels = child(b"dec3").and_then(dec3_channels).unwrap_or(entry.channels),
        _ => {}
    }
    // a btrt wins over the esds
    if let Some(avg) = payload.get(children_off..).and_then(btrt_avg) {
        entry.avg_bitrate = avg;
    }
    Ok(())
}

/// The body of the first `kind` child in `data`, None past a malformed sibling.
fn child_body<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes::find_child(data, boxes::fourcc(kind)).ok().flatten().map(|h| h.body(data))
}

/// Rates at or past this are a broken entry, said as no rate.
const MAX_RATE: u32 = 10_000_000;

/// A rate in range, else 0 for unknown.
fn rate_in_range(rate: f64) -> u32 {
    if (1.0..f64::from(MAX_RATE)).contains(&rate) { rate as u32 } else { 0 }
}

/// The rate of an `srat` body, a version and flags then 32 bits (ISO/IEC 14496-12 12.2.3).
fn srat_rate(srat: &[u8]) -> Option<u32> {
    let rate = srat.get(4..8).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes)?;
    (1..MAX_RATE).contains(&rate).then_some(rate)
}

fn channels_in_range(channels: u32) -> Option<u32> {
    (1..=u32::from(profluens_audio::MAX_CHANNELS)).contains(&channels).then_some(channels)
}

/// The QTFF v2 sound description fields (QTFF Sound Sample Description Version 2, FFmpeg
/// `mov_parse_stsd_audio`). sizeOfStructOnly at 28, the f64 rate at 32, channels at 40,
/// constBitsPerChannel at 48. The v0 fields are fixed placeholders, a cut entry states none.
fn qt_v2_fields(payload: &[u8], entry: &mut SampleEntry) {
    let be32 = |o: usize| payload.get(o..o + 4).and_then(|b| b.try_into().ok());
    let rate = payload.get(32..40).and_then(|b| b.try_into().ok()).map(f64::from_be_bytes);
    entry.sample_rate = rate.map_or(0, rate_in_range);
    entry.channels = be32(40).map(u32::from_be_bytes).and_then(channels_in_range).unwrap_or(0);
    if let Some(bits) = be32(48).map(u32::from_be_bytes).filter(|b| (1..=64).contains(b)) {
        entry.bit_depth = bits;
    }
}

/// An ALACSpecificConfig (Apple ALAC magic cookie), bitDepth at 5, numChannels at 9 and
/// sampleRate at 20. The cookie is what the decoder runs on, so its rate and channels win over
/// the entry's, as FFmpeg's mov.c takes them. A value out of range leaves the entry's.
fn alac_cookie(cookie: &[u8], entry: &mut SampleEntry) {
    entry.bit_depth = cookie.get(5).map_or(entry.bit_depth, |&d| u32::from(d));
    if let Some(channels) = cookie.get(9).and_then(|&c| channels_in_range(u32::from(c))) {
        entry.channels = channels;
    }
    let rate = cookie.get(20..24).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
    if let Some(rate) = rate.filter(|r| (1..MAX_RATE).contains(r)) {
        entry.sample_rate = rate;
    }
    entry.config_record = cookie.to_vec();
    entry.codec_head = cookie.to_vec();
}

/// The three Vorbis headers Xiph laced, as Matroska's CodecPrivate holds them (RFC 9559 12) and
/// FFmpeg writes them, or each behind its 16 bit length, FFmpeg `avpriv_split_xiph_headers`.
/// Without them nothing decodes, the entry stays `bytes`.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn vorbis_head(head: &[u8], entry: &mut SampleEntry) {
    let relaced = laced_of(head);
    let laced = relaced.as_deref().unwrap_or(head);
    if laced.first() != Some(&2) || !laced.windows(7).take(1024).any(|at| at == b"\x01vorbis") {
        return;
    }
    entry.family = "vorbis";
    entry.config_record = laced.to_vec();
    entry.codec_head = laced.to_vec();
}

/// The three headers of `head` Xiph laced, None where each does not follow its 16 bit length.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn laced_of(head: &[u8]) -> Option<Vec<u8>> {
    let (mut rest, mut headers) = (head, [&[][..]; 3]);
    for header in &mut headers {
        let (length, behind) = rest.split_first_chunk::<2>()?;
        (*header, rest) = behind.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
    }
    if !headers[0].starts_with(b"\x01vorbis") {
        return None;
    }
    let mut laced = Vec::with_capacity(head.len() + head.len() / 255);
    laced.push(2);
    for header in &headers[..2] {
        laced.resize(laced.len() + header.len() / 255, 255);
        laced.push((header.len() % 255) as u8);
    }
    headers.iter().for_each(|header| laced.extend_from_slice(header));
    Some(laced)
}

/// The rate and the channels of a `dmlp` body, its format_info, FFmpeg `mov_read_dmlp`. None for
/// a rate or an assignment it has no value for.
fn dmlp_format(dmlp: &[u8]) -> Option<(u32, u32)> {
    /// The channels each bit of an assignment stands for.
    const CHANNELS: [u32; 13] = [2, 1, 1, 2, 2, 2, 2, 1, 1, 2, 2, 1, 1];
    let info = u32::from_be_bytes(*dmlp.first_chunk()?);
    let (rate, eight, six) = (info >> 28, info & 0x1FFF, info >> 15 & 0x1F);
    let base = if rate & 8 == 0 { 48_000 } else { 44_100 };
    let assigned = if eight != 0 { eight } else { six };
    let channels = (CHANNELS.iter().enumerate()).filter(|(bit, _)| assigned >> bit & 1 != 0);
    let channels = channels.map(|(_, channels)| channels).sum();
    (rate & 7 <= 2 && channels != 0).then_some((base << (rate & 7), channels))
}

/// Full bandwidth channels by `acmod`, 1+1 dual mono counted as two (A/52 Table 5.8).
const ACMOD_CHANNELS: [u32; 8] = [2, 1, 2, 3, 3, 4, 4, 5];

/// The channels of a `dac3` body, its acmod and lfeon (ETSI TS 102 366 F.4).
fn dac3_channels(dac3: &[u8]) -> Option<u32> {
    let b = dac3.get(..3)?;
    let v = u32::from_be_bytes([0, b[0], b[1], b[2]]);
    Some(ACMOD_CHANNELS[(v >> 11 & 7) as usize] + (v >> 10 & 1))
}

/// The channels of a `dec3` body's first independent substream, its acmod and lfeon, and those its
/// dependent ones add by chan_loc (ETSI TS 102 366 F.6), as a decoder puts them out.
fn dec3_channels(dec3: &[u8]) -> Option<u32> {
    /// The channels each bit of chan_loc stands for. FFmpeg's muxer writes the first five the other
    /// way round, which adds up to the same.
    const LOCATIONS: [u32; 9] = [2, 2, 1, 1, 2, 2, 2, 1, 1];
    let b = dec3.get(2..5)?;
    let v = u32::from_be_bytes([0, b[0], b[1], b[2]]);
    let own = ACMOD_CHANNELS[(v >> 9 & 7) as usize] + (v >> 8 & 1);
    let added = match dec3.get(5) {
        Some(&low) if v >> 1 & 0xF != 0 => (v & 1) << 8 | u32::from(low),
        _ => 0,
    };
    let added = LOCATIONS.iter().enumerate().filter(|(bit, _)| added >> bit & 1 != 0);
    Some(own + added.map(|(_, channels)| channels).sum::<u32>())
}

/// A native FLAC stream head from a `dfLa` body (RFC 9639 8.1). The first block must be
/// STREAMINFO. The last flag is rewritten. `None` for version != 0 or a short block.
fn flac_head(dfla: &[u8]) -> Option<Vec<u8>> {
    let (head, blocks) = (dfla.get(..4)?, dfla.get(4..)?);
    if head[0] != 0 || blocks.first().is_none_or(|b| b & 0x7F != 0) {
        return None;
    }
    let mut out = Vec::with_capacity(4 + blocks.len());
    out.extend_from_slice(b"fLaC");
    let (mut at, mut last) = (0usize, 4usize);
    while at < blocks.len() {
        let h = blocks.get(at..at + 4)?;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]) as usize;
        let end = (at + 4).checked_add(len).filter(|&e| e <= blocks.len())?;
        last = out.len();
        out.push(h[0] & 0x7F);
        out.extend_from_slice(&blocks[at + 1..end]);
        at = end;
    }
    out[last] |= 0x80;
    Some(out)
}

const TAG_ES_DESCR: u8 = 0x03;
const TAG_DECODER_CONFIG: u8 = 0x04;
const TAG_DECODER_SPECIFIC_INFO: u8 = 0x05;

/// Read one descriptor header at `data[at]` (ISO/IEC 14496-1 8.3.3), at most 4 size octets. The two
/// that hold others end with `data` where writers count more than there is.
fn read_descriptor(data: &[u8], at: usize) -> Option<(u8, core::ops::Range<usize>)> {
    let tag = *data.get(at)?;
    let mut size = 0usize;
    let mut i = at + 1;
    for n in 0.. {
        let b = *data.get(i)?;
        i += 1;
        size = (size << 7) | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            break;
        }
        if n == 3 {
            return None; // 8.3.3 sizeOfInstance uses at most 4 octets
        }
    }
    let end = i.checked_add(size)?;
    let holds = matches!(tag, TAG_ES_DESCR | TAG_DECODER_CONFIG);
    (holds || end <= data.len()).then_some((tag, i..end.min(data.len())))
}

/// Whether an AudioSpecificConfig names MPEG-1/2 layers 1 to 3 or ALS (ISO/IEC 14496-3 Table 1.17),
/// which an AAC decoder does not take. The drafts of MP3onMP4 had 29 for the layers, told from
/// parametric stereo by its extension bits as FFmpeg does.
fn other_than_aac(asc: &[u8]) -> bool {
    let word =
        asc.iter().chain(&[0; 4]).take(4).fold(0u32, |word, &octet| word << 8 | u32::from(octet));
    match word >> 27 {
        29 => word >> 16 & 0x03 != 0 && word >> 10 & 0x3F == 0,
        31 => matches!(32 + (word >> 21 & 0x3F), 32..=34 | 36),
        _ => false,
    }
}

/// `(objectTypeIndication, DecoderSpecificInfo, avgBitrate)` from an `esds` payload (ISO/IEC
/// 14496-14 5.6, 14496-1 7.2.6.5). `None` on any structural violation.
fn parse_esds(payload: &[u8]) -> Option<(u8, Vec<u8>, u32)> {
    let (tag, es) = read_descriptor(payload, 4)?;
    if tag != TAG_ES_DESCR {
        return None;
    }
    let es_data = &payload[es];
    let flags = *es_data.get(2)?;
    let mut at = 3usize;
    if flags & 0x80 != 0 {
        at += 2; // dependsOn_ES_ID
    }
    if flags & 0x40 != 0 {
        at += 1 + *es_data.get(at)? as usize; // URLlength + URLstring
    }
    if flags & 0x20 != 0 {
        at += 2; // OCR_ES_Id
    }
    while at < es_data.len() {
        let (tag, r) = read_descriptor(es_data, at)?;
        if tag == TAG_DECODER_CONFIG {
            let dc = &es_data[r];
            let oti = *dc.first()?;
            // behind streamType, bufferSizeDB and maxBitrate
            let avg = dc.get(9..13).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            let mut dat = 13usize;
            while dat < dc.len() {
                let (t, r) = read_descriptor(dc, dat)?;
                if t == TAG_DECODER_SPECIFIC_INFO {
                    return Some((oti, dc[r].to_vec(), avg));
                }
                dat = r.end;
            }
            return Some((oti, Vec::new(), avg)); // no DecoderSpecificInfo
        }
        at = r.end;
    }
    None
}

#[cfg(test)]
mod tests {

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn colr_mdcv_and_clli_state_the_colour() {
        let mut nclx = b"nclx".to_vec();
        nclx.extend_from_slice(&[0, 9, 0, 16, 0, 9, 0x00]);
        let mut mdcv = Vec::new();
        for v in [8500u16, 39850, 6550, 2300, 35400, 14600, 15635, 16450] {
            mdcv.extend_from_slice(&v.to_be_bytes());
        }
        mdcv.extend_from_slice(&10_000_000u32.to_be_bytes());
        mdcv.extend_from_slice(&50u32.to_be_bytes());
        let children = [
            bx(b"hvcC", &[1, 2, 3]),
            bx(b"colr", &nclx),
            bx(b"mdcv", &mdcv),
            bx(b"clli", &[3, 0xE8, 1, 0x90]),
        ]
        .concat();
        let c = visual_colour(&children);
        assert_eq!((c.matrix, c.range), (Some(Matrix::Bt2020), Some(Range::Limited)));
        assert_eq!((c.transfer, c.primaries), (Some(TransferFn::Pq), Some(Primaries::Bt2020)));
        assert_eq!(c.hdr.mastering.primaries, [[35400, 14600], [8500, 39850], [6550, 2300]]);
        assert_eq!(
            (c.hdr.mastering.max_luminance, c.hdr.mastering.min_luminance),
            (10_000_000, 50)
        );
        assert_eq!((c.hdr.light.max_cll, c.hdr.light.max_fall), (1000, 400));
        let other =
            [bx(b"colr", b"prof\x00\x00\x00\x00\x00\x00\x00"), bx(b"mdcv", &mdcv[..20])].concat();
        assert_eq!(visual_colour(&other), StreamColor::default());
        let behind = [bx(b"colr", b"prof\x00\x00\x00\x00\x00\x00\x00"), children].concat();
        assert_eq!(visual_colour(&behind), c, "behind an ICC profile");
    }

    use super::*;

    #[test]
    fn family_mapping_covers_the_box_types() {
        assert_eq!(family_for(*b"avc1"), "h264/annexb");
        assert_eq!(family_for(*b"avc3"), "h264/annexb");
        assert_eq!(family_for(*b"hvc1"), "h265/annexb");
        assert_eq!(family_for(*b"hev1"), "h265/annexb");
        assert_eq!(family_for(*b"vp09"), "vp9");
        assert_eq!(family_for(*b"av01"), "av1");
        assert_eq!(family_for(*b"Opus"), "opus");
        assert_eq!(family_for(*b"ac-3"), "ac3");
        assert_eq!(family_for(*b"ec-3"), "eac3");
        assert_eq!(family_for(*b"mp4a"), "bytes", "mp4a waits for its esds");
        assert_eq!(family_for(*b"fLaC"), "flac");
        assert_eq!(family_for(*b"alac"), "alac");
        assert_eq!(family_for(*b".mp3"), "mp3");
        assert_eq!(family_for(*b"tx3g"), "subtitle/srt");
        assert_eq!(family_for(*b"wvtt"), "subtitle/vtt");
        assert_eq!(family_for(*b"stpp"), "subtitle/ttml");
        assert_eq!(family_for(*b"twos"), "audio/raw");
        assert_eq!(family_for(*b"mp4v"), "bytes", "mp4v waits for its esds");
        for (kinds, family) in [
            (&[*b"m2v1", *b"hdv3", *b"mx5p", *b"xdva", *b"xd5c", *b"AVmp"][..], "mpeg2"),
            (&[*b"m1v ", *b"mpeg"], "mpeg1"),
            (&[*b"XVID", *b"DX50", *b"divx"], "mpeg4/asp"),
            (&[*b"H264", *b"x264"], "h264/annexb"),
            (&[*b"mp4s"], "bytes"),
            (&[*b"vp08"], "vp8"),
            (&[*b"avc2", *b"avc4"], "h264/annexb"),
            (&[*b"sac3", *b"ms\x20\x00"], "ac3"),
            (&[*b"dtsc", *b"dtsh", *b"dtsl", *b"dtse"], "dts"),
            (&[*b".mp2", *b"mp3 ", *b"ms\x00\x55"], "mp3"),
            (&[*b"mlpa"], "truehd"),
            (&[*b"NONE", *b"42ni", *b"23ni"], "audio/raw"),
            // no decoder has them
            (&[*b"jpeg", *b"mjpa", *b"ima4", *b"MAC3", *b"ulaw", *b"samr", *b"s263"], "bytes"),
            (&[*b"hdv0", *b"mx6n", *b"xd52"], "bytes"),
        ] {
            for kind in kinds {
                assert_eq!(family_for(*kind), family, "{}", kind.escape_ascii());
            }
        }
        assert_eq!(family_for(*b"xxxx"), "bytes", "unknown, the bytes fallback");
    }

    /// QuickTime written from an AVI keeps its BITMAPINFOHEADER in a `strf`.
    #[test]
    fn a_strf_holds_the_config_behind_its_header() {
        let avcc = [
            &[1u8, 0x42, 0x00, 0x0A, 0xFF, 0xE1, 0, 4, 0x67, 0x42, 0x00, 0x0A, 1, 0, 4][..],
            &[0x68, 0xCE, 0x3C, 0x80],
        ]
        .concat();
        let of = |kind: &[u8; 4], extra: &[u8]| {
            let strf = box_bytes(b"strf", &[&[0u8; 40][..], extra].concat());
            stsd_of(kind, &[&[0u8; 78][..], &strf].concat())
        };
        let entry = of(b"H264", &avcc);
        assert_eq!(
            (entry.family, entry.reframer),
            ("h264/annexb", Reframer::Nal { length_size: 4 })
        );
        assert_eq!(entry.config_record, avcc);
        assert_eq!(entry.codec_head.len(), 16, "both sets behind start codes");
        for extra in [&[][..], &[0, 0, 0, 1, 0x67]] {
            assert_eq!(of(b"H264", extra).reframer, Reframer::Untold);
        }
        let entry = of(b"divx", &[0, 0, 1, 0xB0]);
        assert_eq!((entry.family, &entry.codec_head[..]), ("mpeg4/asp", &[0, 0, 1, 0xB0][..]));
        assert!(of(b"divx", &[]).codec_head.is_empty());
    }

    #[test]
    fn stsd_avc1_yields_dims_and_annex_b_head() {
        let sps = [0x67u8, 0x42, 0x00, 0x0A];
        let pps = [0x68u8, 0xCE, 0x3C, 0x80];
        let mut avcc = vec![1u8, 0x42, 0x00, 0x0A, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps);
        let avcc_box = box_bytes(b"avcC", &avcc);

        let mut ve = vec![0u8; 78];
        ve[24..26].copy_from_slice(&640u16.to_be_bytes());
        ve[26..28].copy_from_slice(&480u16.to_be_bytes());
        ve.extend_from_slice(&avcc_box);
        let avc1_box = box_bytes(b"avc1", &ve);

        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&avc1_box);

        let entry = parse_stsd(&stsd).unwrap();
        assert_eq!(entry.kind, *b"avc1");
        assert_eq!(entry.family, "h264/annexb");
        assert_eq!((entry.width, entry.height), (640, 480));
        assert!(matches!(entry.reframer, Reframer::Nal { length_size: 4 }));
        let mut want = Vec::new();
        for nal in [&sps[..], &pps[..]] {
            want.extend_from_slice(&[0, 0, 0, 1]);
            want.extend_from_slice(nal);
        }
        assert_eq!(entry.codec_head, want);
    }

    #[test]
    fn stsd_vp09_is_passthrough_with_dims() {
        let mut ve = vec![0u8; 78];
        ve[24..26].copy_from_slice(&128u16.to_be_bytes());
        ve[26..28].copy_from_slice(&96u16.to_be_bytes());
        let vp09_box = box_bytes(b"vp09", &ve);
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&vp09_box);
        let entry = parse_stsd(&stsd).unwrap();
        assert_eq!(entry.family, "vp9");
        assert_eq!((entry.width, entry.height), (128, 96));
        assert!(matches!(entry.reframer, Reframer::Passthrough));
        assert!(entry.codec_head.is_empty());
        assert_eq!(entry.par, (0, 0));
    }

    #[test]
    fn stsd_pasp_states_the_pixel_aspect() {
        let entry_with = |pasp: &[u8]| {
            let mut ve = vec![0u8; 78];
            ve[24..26].copy_from_slice(&720u16.to_be_bytes());
            ve[26..28].copy_from_slice(&480u16.to_be_bytes());
            ve.extend_from_slice(&box_bytes(b"pasp", pasp));
            let mut stsd = vec![0u8; 4];
            stsd.extend_from_slice(&1u32.to_be_bytes());
            stsd.extend_from_slice(&box_bytes(b"vp09", &ve));
            parse_stsd(&stsd).unwrap()
        };
        let par = [32u32.to_be_bytes(), 27u32.to_be_bytes()].concat();
        assert_eq!(entry_with(&par).par, (32, 27));
        let zero = [32u32.to_be_bytes(), 0u32.to_be_bytes()].concat();
        assert_eq!(entry_with(&zero).par, (0, 0), "a 0 states none");
        assert_eq!(entry_with(&par[..6]).par, (0, 0), "cut");
    }

    #[test]
    fn stsd_mp4a_audio_params() {
        let mut ae = vec![0u8; 28];
        ae[16..18].copy_from_slice(&2u16.to_be_bytes()); // channelcount
        ae[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes()); // 16.16 samplerate
        let mp4a_box = box_bytes(b"mp4a", &ae);
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&mp4a_box);
        let entry = parse_stsd(&stsd).unwrap();
        assert_eq!(entry.family, "bytes");
        assert_eq!((entry.channels, entry.sample_rate), (2, 48_000));
        assert!(entry.config_record.is_empty(), "no esds → no ASC");
    }

    fn esds_body(oti: u8, asc: &[u8], long_sizes: bool) -> Vec<u8> {
        let size = |v: &mut Vec<u8>, n: usize| {
            if long_sizes {
                v.extend_from_slice(&[0x80, 0x80, 0x80 | (n >> 7) as u8, n as u8 & 0x7F]);
            } else {
                v.push(n as u8);
            }
        };
        let mut dsi = vec![TAG_DECODER_SPECIFIC_INFO];
        size(&mut dsi, asc.len());
        dsi.extend_from_slice(asc);
        let mut dc_payload = vec![oti, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        dc_payload.extend_from_slice(&dsi);
        let mut dc = vec![TAG_DECODER_CONFIG];
        size(&mut dc, dc_payload.len());
        dc.extend_from_slice(&dc_payload);
        let mut es_payload = vec![0, 1, 0];
        es_payload.extend_from_slice(&dc);
        let mut es = vec![TAG_ES_DESCR];
        size(&mut es, es_payload.len());
        es.extend_from_slice(&es_payload);
        let mut body = vec![0u8; 4];
        body.extend_from_slice(&es);
        body
    }

    fn mp4a_entry(esds: &[u8], rate: u32, channels: u16) -> Vec<u8> {
        let mut ae = vec![0u8; 28];
        ae[16..18].copy_from_slice(&channels.to_be_bytes());
        ae[24..28].copy_from_slice(&(rate << 16).to_be_bytes());
        ae.extend_from_slice(&box_bytes(b"esds", esds));
        ae
    }

    #[test]
    fn stsd_mp4a_with_esds_promotes_to_aac() {
        // AAC-LC, 48 kHz, 2 channels (ISO/IEC 14496-3 1.6.2.1).
        let asc = [0x11u8, 0x90];
        let ae = mp4a_entry(&esds_body(0x40, &asc, false), 48_000, 2);
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&box_bytes(b"mp4a", &ae));
        let entry = parse_stsd(&stsd).unwrap();
        assert_eq!(entry.family, "aac");
        assert_eq!((entry.channels, entry.sample_rate), (2, 48_000));
        assert_eq!(entry.config_record, asc, "CodecPrivate = the ASC verbatim");
        assert_eq!(entry.codec_head, asc, "in-band head = the ASC (first-buffer contract)");
        assert!(matches!(entry.reframer, Reframer::Passthrough), "raw AAC AUs, no reframe");
    }

    #[test]
    fn an_mp4a_is_of_the_codec_its_object_type_names() {
        let headers =
            [[&b"\x01vorbis"[..], &[0; 23]].concat(), vec![3; 260], b"\x05vorbis".to_vec()];
        let laced = [&[2, 30, 255, 5][..], &headers.concat()].concat();
        let told = headers
            .map(|header| [&[(header.len() >> 8) as u8, header.len() as u8], &header[..]].concat());
        let told = told.concat();
        for (oti, config, family) in [
            // ADTS samples state what the entry does not
            (0x40, &[][..], "aac"),
            (0x67, &[], "aac"),
            (0xA5, &[], "ac3"),
            (0xA6, &[], "eac3"),
            (0xA9, &[], "dts"),
            (0xDD, &laced, "vorbis"),
            (0xDD, &told, "vorbis"),
            (0xDD, &told[..told.len() - 1], "bytes"),
            (0xDD, &[], "bytes"),
            (0xE1, &[], "bytes"),
        ] {
            let entry = stsd_of(b"mp4a", &mp4a_entry(&esds_body(oti, config, true), 48_000, 6));
            assert_eq!((entry.family, entry.channels), (family, 6), "{oti:#x}");
            let head = if family == "vorbis" { &laced[..] } else { &[] };
            assert_eq!((&entry.codec_head[..], &entry.config_record[..]), (head, head));
        }
    }

    /// Every H.264 and H.265 entry holds NALs behind their length and no other does.
    #[test]
    fn the_entries_of_nals_are_those_of_their_families() {
        let kinds = [b"avc1", b"avc2", b"avc3", b"avc4", b"hvc1", b"hev1", b"dvh1", b"dvhe"];
        for kind in kinds.into_iter().chain([b"dva1", b"dvav", b"vp09", b"mp4v", b"mp4a"]) {
            let nal = matches!(family_for(*kind), "h264/annexb" | "h265/annexb");
            assert_eq!(is_nal_entry(kind), nal, "{}", kind.escape_ascii());
        }
    }

    #[test]
    fn an_mp4v_of_vp9_has_no_head() {
        let esds = box_bytes(b"esds", &esds_body(0xB1, &[1, 2, 3], false));
        let entry = stsd_of(b"mp4v", &[&[0u8; 78][..], &esds].concat());
        assert_eq!((entry.family, entry.codec_head.len()), ("vp9", 0));
        assert!(entry.config_record.is_empty());
    }

    #[test]
    fn an_msvo_is_vorbis_by_its_glbl() {
        let laced = [&[2, 30, 1][..], b"\x01vorbis", &[0; 24], b"\x05vorbis"].concat();
        let sound = |children: &[u8]| {
            let mut entry = [0u8; 28];
            entry[17] = 2;
            entry[24..26].copy_from_slice(&44_100u16.to_be_bytes());
            stsd_of(b"msVo", &[&entry[..], children].concat())
        };
        let entry = sound(&box_bytes(b"glbl", &laced));
        assert_eq!((entry.family, &entry.codec_head), ("vorbis", &laced));
        assert_eq!(sound(&[]).family, "bytes", "no headers");
    }

    /// `raw ` is offset binary of 8 bits, of 16 as `twos` (FFmpeg `mov_parse_stsd_audio`).
    #[test]
    fn raw_sound_of_16_bits_is_signed_and_big_endian() {
        let shape = |kind: &[u8; 4], depth: u8| {
            let mut entry = vec![0u8; 28];
            (entry[17], entry[19]) = (1, depth);
            entry[24..26].copy_from_slice(&8000u16.to_be_bytes());
            let entry = stsd_of(kind, &entry);
            (entry.pcm.expect("pcm"), entry.reframer)
        };
        for kind in [b"raw ", b"NONE"] {
            let (pcm, reframer) = shape(kind, 16);
            assert_eq!(pcm, Pcm { sample: "s16", frame: 2 });
            assert!(matches!(reframer, Reframer::Swap { width: 2 }));
            let (pcm, reframer) = shape(kind, 8);
            assert_eq!(pcm, Pcm { sample: "u8", frame: 1 });
            assert!(matches!(reframer, Reframer::Passthrough));
        }
    }

    #[test]
    fn a_truehd_entry_has_a_rate_of_32_bits_and_its_layout_in_the_dmlp() {
        let entry = |rate: u32, format: Option<u32>| {
            let mut entry = vec![0u8; 28];
            entry[17] = 2;
            entry[24..28].copy_from_slice(&rate.to_be_bytes());
            let dmlp = format.map(|format| [&format.to_be_bytes()[..], &[0; 6]].concat());
            entry.extend(dmlp.map_or(Vec::new(), |dmlp| box_bytes(b"dmlp", &dmlp)));
            let entry = stsd_of(b"mlpa", &entry);
            assert_eq!(entry.family, "truehd");
            (entry.sample_rate, entry.channels)
        };
        assert_eq!(entry(192_000, None), (192_000, 2));
        // 96 kHz, 5.1 in the assignment of six channels, 7.1 in that of eight
        assert_eq!(entry(96_000, Some(1 << 28 | 0x0F << 15)), (96_000, 6));
        assert_eq!(entry(96_000, Some(1 << 28 | 0x0F << 15 | 0x4F)), (96_000, 8));
        assert_eq!(entry(88_200, Some(9 << 28 | 1)), (88_200, 2));
        assert_eq!(entry(48_000, Some(0xF << 28 | 1)), (48_000, 2), "no rate");
    }

    /// An entry of one of these too short for its fields stays, as one not known does.
    #[test]
    fn a_broken_quicktime_entry_leaves_its_track_as_bytes() {
        for kind in [b"m2v1", b"XVID", b"vp08", b"dtsc", b"mlpa"] {
            assert_eq!(stsd_of(kind, &[0; 10]).family, "bytes", "{}", kind.escape_ascii());
        }
    }

    fn stsd_of(kind: &[u8; 4], entry: &[u8]) -> SampleEntry {
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&box_bytes(kind, entry));
        parse_stsd(&stsd).unwrap()
    }

    /// The configs of the MP3onMP4 conformance streams (ISO/IEC 14496-26) name layer 3 by 34 and,
    /// of the draft, by 29, which is parametric stereo else.
    #[test]
    fn an_asc_of_another_codec_is_not_aac() {
        let family = |asc: &[u8]| {
            let entry = stsd_of(b"mp4a", &mp4a_entry(&esds_body(0x40, asc, false), 48_000, 2));
            assert_eq!(entry.config_record, asc);
            entry.family
        };
        // escaped types are 31 and six bits of the rest, here at 48 kHz in stereo
        let escaped = |object: u16| {
            let bits = u32::from(31 << 6 | (object - 32)) << 21 | 3 << 17 | 2 << 13;
            family(&bits.to_be_bytes())
        };
        for object in [32, 33, 34, 36] {
            assert_eq!(escaped(object), "bytes", "{object}");
        }
        assert_eq!(escaped(42), "aac");
        assert_eq!((family(&[0xE8, 0x35]), family(&[0xE8, 0xB5])), ("bytes", "bytes"));
        // HE-AAC v2, a 24 kHz mono core to 48 kHz
        assert_eq!(family(&[0xEB, 0x09, 0x88, 0x00]), "aac");
    }

    #[test]
    fn an_entry_without_a_record_takes_units_behind_start_codes_too() {
        let unit = [0u8, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 1, 0x41, 0x9A];
        let prefixed = [0u8, 0, 0, 3, 0x65, 0x88, 0x84, 0, 0, 0, 2, 0x41, 0x9A];
        let framed = [0u8, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 1, 0x41, 0x9A];
        for record in [Vec::new(), box_bytes(b"avcC", &[])] {
            let mut avc1 = [vec![0u8; 78], record].concat();
            avc1[24..28].copy_from_slice(&[1, 0x90, 1, 0x30]);
            let entry = stsd_of(b"avc1", &avc1);
            assert_eq!(entry.reframer, Reframer::Untold);
            let mut out = Vec::new();
            assert_eq!(entry.reframer.reframe_into(&unit, &mut out).unwrap(), unit);
            assert_eq!(entry.reframer.reframe_into(&unit[7..], &mut out).unwrap(), &unit[7..]);
            assert_eq!(entry.reframer.reframe_into(&prefixed, &mut out).unwrap(), framed);
            assert!(entry.reframer.reframe_into(&prefixed[..12], &mut out).is_err(), "cut");
            let (mut whole, mut coded) = (prefixed, unit);
            assert!(entry.reframer.reframe_in_place(&mut whole) && whole == framed);
            assert!(!entry.reframer.reframe_in_place(&mut coded) && coded == unit);
            // under a record that states lengths too
            let stated = Reframer::Nal { length_size: 4 };
            assert_eq!(stated.reframe_into(&unit, &mut out).unwrap(), unit);
            assert_eq!(stated.reframe_into(&prefixed, &mut out).unwrap(), framed);
            assert!(stated.reframe_into(&prefixed[..12], &mut out).is_err(), "cut");
        }
    }

    #[test]
    fn the_asc_states_the_channels_and_an_explicit_sbr_rate() {
        // LC 48 kHz 5.1 in an entry that says stereo
        let e = stsd_of(b"mp4a", &mp4a_entry(&esds_body(0x40, &[0x11, 0xB0], false), 48_000, 2));
        assert_eq!((e.channels, e.sample_rate), (6, 48_000));
        // HE-AAC, a 24 kHz core with hierarchical SBR to 48 kHz, the entry at the core rate
        let he = [0x2B, 0x11, 0x88, 0x00];
        let e = stsd_of(b"mp4a", &mp4a_entry(&esds_body(0x40, &he, false), 24_000, 2));
        assert_eq!((e.channels, e.sample_rate), (2, 48_000));
        // implicit SBR is not seen in the ASC, the entry's rate stands
        let e = stsd_of(b"mp4a", &mp4a_entry(&esds_body(0x40, &[0x13, 0x10], false), 48_000, 2));
        assert_eq!((e.channels, e.sample_rate), (2, 48_000));
        // a program config element leaves the entry's count
        let e = stsd_of(b"mp4a", &mp4a_entry(&esds_body(0x40, &[0x11, 0x80], false), 48_000, 4));
        assert_eq!(e.channels, 4);
    }

    fn ac3_entry(kind: &[u8; 4], config: &[u8]) -> Vec<u8> {
        let mut ae = vec![0u8; 28];
        ae[16..18].copy_from_slice(&2u16.to_be_bytes());
        ae[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        let child = if kind == b"ac-3" { b"dac3" } else { b"dec3" };
        ae.extend_from_slice(&box_bytes(child, config));
        ae
    }

    #[test]
    fn dac3_and_dec3_state_the_channels() {
        // fscod 0, bsid 8, bsmod 0, acmod 7, lfeon 1, bit_rate_code 15
        let e = stsd_of(b"ac-3", &ac3_entry(b"ac-3", &[0x10, 0x3D, 0xE0]));
        assert_eq!((e.family, e.channels), ("ac3", 6));
        // acmod 2, no LFE
        let e = stsd_of(b"ac-3", &ac3_entry(b"ac-3", &[0x10, 0x10, 0x00]));
        assert_eq!(e.channels, 2);
        // data_rate 640, one substream, fscod 0, bsid 16, acmod 7, lfeon 1, no dependents
        let e = stsd_of(b"ec-3", &ac3_entry(b"ec-3", &[0x14, 0x00, 0x20, 0x0F, 0x00]));
        assert_eq!((e.family, e.channels), ("eac3", 6));
        // acmod 1, mono
        let e = stsd_of(b"ec-3", &ac3_entry(b"ec-3", &[0x14, 0x00, 0x20, 0x02, 0x00]));
        assert_eq!(e.channels, 1);
        let e = stsd_of(b"ec-3", &ac3_entry(b"ec-3", &[0x14, 0x00]));
        assert_eq!(e.channels, 2, "a cut dec3 leaves the entry's count");
        // 5.1 or stereo and one dependent substream at chan_loc
        let extended = |acmod_lfe: u8, chan_loc: u16| {
            let [high, low] = (1 << 9 | chan_loc).to_be_bytes();
            let config = [0x14, 0x00, 0x20, acmod_lfe, high, low];
            stsd_of(b"ec-3", &ac3_entry(b"ec-3", &config)).channels
        };
        assert_eq!(extended(0x0F, 0x002), 8, "7.1, the rear pair");
        assert_eq!(extended(0x0F, 0x010), 8, "7.1 as FFmpeg writes it");
        assert_eq!(extended(0x0F, 0x004), 7, "6.1");
        assert_eq!(extended(0x0F, 0x042), 10, "two pairs");
        assert_eq!(extended(0x0F, 0x100), 7, "a second LFE, the ninth bit");
        assert_eq!(extended(0x0F, 0), 6, "its channels take the place of the first's");
        let cut = stsd_of(b"ec-3", &ac3_entry(b"ec-3", &[0x14, 0x00, 0x20, 0x0F, 0x02]));
        assert_eq!(cut.channels, 6, "cut ahead of chan_loc");
    }

    #[test]
    fn esds_long_expandable_sizes_parse() {
        let asc = [0x12u8, 0x08]; // AOT=2, freq index 4 = 44.1 kHz, 1 channel
        let ae = mp4a_entry(&esds_body(0x40, &asc, true), 44_100, 1);
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&box_bytes(b"mp4a", &ae));
        let entry = parse_stsd(&stsd).unwrap();
        assert_eq!(entry.family, "aac");
        assert_eq!(entry.config_record, asc);
    }

    /// The outer sizes of QuickTime's sample files count a descriptor their `esds` lacks.
    #[test]
    fn an_esds_that_counts_too_much_is_read_to_its_end() {
        for (at, more) in [(5, 5), (5, 0x40), (10, 1)] {
            let mut esds = esds_body(0x40, &[0x12, 0x90], false);
            assert!([TAG_ES_DESCR, TAG_DECODER_CONFIG].contains(&esds[at - 1]));
            esds[at] += more;
            let entry = stsd_of(b"mp4a", &mp4a_entry(&esds, 32_000, 2));
            assert_eq!((entry.family, &entry.codec_head[..]), ("aac", &[0x12, 0x90][..]));
        }
        let mut esds = esds_body(0x40, &[0x12, 0x90], false);
        esds.pop();
        let entry = stsd_of(b"mp4a", &mp4a_entry(&esds, 32_000, 2));
        assert_eq!(entry.family, "bytes", "a config cut short is none");
    }

    #[test]
    fn esds_mpeg_audio_is_mp3() {
        let stsd_of = |esds: &[u8]| {
            let mut stsd = vec![0u8; 4];
            stsd.extend_from_slice(&1u32.to_be_bytes());
            stsd.extend_from_slice(&box_bytes(b"mp4a", &mp4a_entry(esds, 44_100, 2)));
            parse_stsd(&stsd).unwrap()
        };
        for oti in [0x6B, 0x69] {
            let entry = stsd_of(&esds_body(oti, &[0x11, 0x90], false));
            assert_eq!(entry.family, "mp3");
            assert!(entry.config_record.is_empty() && entry.codec_head.is_empty());
        }
        let ffmpeg = [
            0, 0, 0, 0, 0x03, 0x80, 0x80, 0x80, 0x1B, 0, 1, 0, 0x04, 0x80, 0x80, 0x80, 0x0D, 0x6B,
            0x15, 0, 0, 0, 0, 0, 0xFB, 0x89, 0, 0, 0xFB, 0x89, 0x06, 0x80, 0x80, 0x80, 0x01, 0x02,
        ];
        assert_eq!(stsd_of(&ffmpeg).family, "mp3");
    }

    fn mp4v_stsd(esds: Option<&[u8]>) -> Vec<u8> {
        let mut ve = vec![0u8; 78];
        ve[24..26].copy_from_slice(&176u16.to_be_bytes());
        ve[26..28].copy_from_slice(&144u16.to_be_bytes());
        if let Some(esds) = esds {
            ve.extend_from_slice(&box_bytes(b"esds", esds));
        }
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&box_bytes(b"mp4v", &ve));
        stsd
    }

    #[test]
    fn mp4v_takes_its_family_and_decoder_specific_info_from_the_esds() {
        // visual_object_sequence_start_code and a video_object_start_code (14496-2 6.2.2).
        let vol = [0u8, 0, 1, 0xB0, 0x01, 0, 0, 1, 0x00];
        for (oti, family) in [
            (0x20, "mpeg4/asp"),
            (0x60, "mpeg2"),
            (0x61, "mpeg2"),
            (0x65, "mpeg2"),
            (0x6A, "mpeg1"),
        ] {
            let e = parse_stsd(&mp4v_stsd(Some(&esds_body(oti, &vol, oti == 0x20)))).unwrap();
            assert_eq!((e.family, e.width, e.height), (family, 176, 144), "oti {oti:#X}");
            assert_eq!(e.config_record, vol);
            assert_eq!(e.codec_head, vol, "the DSI leads in band");
            assert!(matches!(e.reframer, Reframer::Passthrough), "plain elementary frames");
        }
        // FFmpeg's MPEG-2 Main esds, no DecoderSpecificInfo, the sequence header is in band.
        let ffmpeg = [
            0, 0, 0, 0, 0x03, 0x80, 0x80, 0x80, 0x1B, 0, 1, 0, 0x04, 0x80, 0x80, 0x80, 0x0D, 0x61,
            0x11, 0, 0, 0, 0, 0x03, 0x0D, 0x40, 0, 0x02, 0x9F, 0, 0x06, 0x80, 0x80, 0x80, 0x01,
            0x02,
        ];
        let e = parse_stsd(&mp4v_stsd(Some(&ffmpeg))).unwrap();
        assert_eq!(e.family, "mpeg2");
        assert!(e.codec_head.is_empty() && e.config_record.is_empty());
        for (esds, why) in [
            (Some(esds_body(0x21, &vol, false)), "H.264 by OTI is not taken here"),
            (Some(esds_body(0x6C, &vol, false)), "JPEG"),
            (Some(vec![0, 0, 0, 0, 0x03, 0x7F]), "a broken esds"),
            (None, "no esds"),
        ] {
            let e = parse_stsd(&mp4v_stsd(esds.as_deref())).unwrap();
            assert_eq!(e.family, "bytes", "{why}");
            assert!(e.codec_head.is_empty(), "{why}");
        }
        let mut short = vec![0u8; 4];
        short.extend_from_slice(&1u32.to_be_bytes());
        short.extend_from_slice(&box_bytes(b"mp4v", &[0u8; 40]));
        assert_eq!(parse_stsd(&short).unwrap().family, "bytes", "a cut entry stays bytes");
    }

    fn audio_stsd(kind: &[u8; 4], rate: u32, child: &[u8]) -> Vec<u8> {
        let mut ae = vec![0u8; 28];
        ae[16..18].copy_from_slice(&2u16.to_be_bytes());
        ae[24..28].copy_from_slice(&(rate << 16).to_be_bytes());
        ae.extend_from_slice(child);
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&box_bytes(kind, &ae));
        stsd
    }

    /// A QTFF v2 `lpcm` entry, its rate, channels, depth and flags in the v2 fields.
    fn lpcm_stsd(rate: f64, channels: u32, bits: u32, flags: u32) -> Vec<u8> {
        let mut ae = vec![0u8; 28];
        ae[8..10].copy_from_slice(&2u16.to_be_bytes());
        ae[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        for word in [72u32.to_be_bytes().to_vec(), rate.to_be_bytes().to_vec()] {
            ae.extend_from_slice(&word);
        }
        for v in [channels, 0x7F00_0000, bits, flags, channels * bits / 8, 1] {
            ae.extend_from_slice(&v.to_be_bytes());
        }
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&box_bytes(b"lpcm", &ae));
        stsd
    }

    #[test]
    fn lpcm_v2_takes_rate_channels_and_format_from_its_fields() {
        let e = parse_stsd(&lpcm_stsd(44_100.0, 6, 24, 0x4)).unwrap();
        assert_eq!((e.family, e.sample_rate, e.channels), ("audio/raw", 44_100, 6));
        assert_eq!(e.pcm, Some(Pcm { sample: "s24", frame: 18 }));
        assert!(matches!(e.reframer, Reframer::Passthrough));
        let e = parse_stsd(&lpcm_stsd(96_000.0, 2, 32, 0x1 | 0x2)).unwrap();
        assert_eq!(e.pcm, Some(Pcm { sample: "f32", frame: 8 }));
        assert!(matches!(e.reframer, Reframer::Swap { width: 4 }));
        let unsigned = parse_stsd(&lpcm_stsd(48_000.0, 2, 16, 0)).unwrap();
        assert_eq!(unsigned.pcm, Some(Pcm { sample: "s16", frame: 4 }));
        assert!(matches!(unsigned.reframer, Reframer::Flip { width: 2, big: false }));
        let unsigned_be = parse_stsd(&lpcm_stsd(48_000.0, 1, 24, 0x2)).unwrap();
        assert_eq!(unsigned_be.pcm, Some(Pcm { sample: "s24", frame: 3 }));
        assert!(matches!(unsigned_be.reframer, Reframer::Flip { width: 3, big: true }));
        let odd = parse_stsd(&lpcm_stsd(48_000.0, 2, 12, 0x4)).unwrap();
        assert_eq!((odd.family, odd.pcm), ("bytes", None), "12 bits has no name");
        let bad = parse_stsd(&lpcm_stsd(f64::NAN, 2, 16, 0x4)).unwrap();
        assert_eq!(bad.pcm, None);
    }

    #[test]
    fn flac_in_mp4_rebuilds_the_stream_head() {
        let mut info = vec![0x00, 0, 0, 34, 0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0];
        info.extend_from_slice(&[0x17, 0x70, 0x01, 0xF0]);
        info.extend_from_slice(&[0u8; 20]);
        let blocks = [&info[..], &[0x01, 0, 0, 2, 0, 0]].concat();
        let dfla = box_bytes(b"dfLa", &[&[0u8, 0, 0, 0][..], &blocks].concat());
        let entry = parse_stsd(&audio_stsd(b"fLaC", 0, &dfla)).unwrap();
        assert_eq!(entry.family, "flac");
        assert_eq!(&entry.codec_head[..4], b"fLaC");
        assert_eq!(entry.codec_head.len(), 4 + blocks.len());
        assert_eq!(
            (entry.codec_head[4], entry.codec_head[4 + 38]),
            (0x00, 0x81),
            "only the last block is flagged"
        );
        assert_eq!(entry.sample_rate, 96_000, "the rate STREAMINFO states");
        assert_eq!(entry.bit_depth, 32, "the depth STREAMINFO states");
        assert_eq!(entry.config_record, entry.codec_head);
        for bad in [
            [&[1u8, 0, 0, 0][..], &blocks].concat(),
            [&[0u8; 4][..], &blocks[38..]].concat(),
            [&[0u8; 4][..], &blocks[..30]].concat(),
        ] {
            let entry =
                parse_stsd(&audio_stsd(b"fLaC", 44_100, &box_bytes(b"dfLa", &bad))).unwrap();
            assert_eq!(entry.family, "flac");
            assert!(entry.codec_head.is_empty(), "{bad:02X?}");
        }
    }

    #[test]
    fn alac_and_text_entries_name_their_families() {
        let cookie = [0u8, 0, 0x10, 0, 0, 0x10, 0x28, 0x0A, 0x0E, 2, 0, 0xFF];
        let alac = box_bytes(b"alac", &[&[0u8; 4][..], &cookie].concat());
        let entry = parse_stsd(&audio_stsd(b"alac", 44_100, &alac)).unwrap();
        assert_eq!((entry.family, entry.sample_rate, entry.channels), ("alac", 44_100, 2));
        assert_eq!(entry.config_record, cookie);
        for (kind, family) in
            [(b"tx3g", "subtitle/srt"), (b"wvtt", "subtitle/vtt"), (b"stpp", "subtitle/ttml")]
        {
            let mut stsd = vec![0u8; 4];
            stsd.extend_from_slice(&1u32.to_be_bytes());
            stsd.extend_from_slice(&box_bytes(kind, &[0u8; 8]));
            assert_eq!(parse_stsd(&stsd).unwrap().family, family);
        }
    }

    #[test]
    fn an_entry_states_its_bitrate_and_an_audio_one_its_depth() {
        let btrt = |avg: u32| {
            let body = [&[0u8; 4][..], &9_000_000u32.to_be_bytes(), &avg.to_be_bytes()].concat();
            box_bytes(b"btrt", &body)
        };
        let mut esds = esds_body(0x40, &[0x11, 0x90], false);
        // the DecoderConfigDescriptor's avgBitrate, 13 octets into its 15 octet head
        let dc = esds.iter().position(|&b| b == TAG_DECODER_CONFIG).unwrap() + 2;
        esds[dc + 9..dc + 13].copy_from_slice(&128_000u32.to_be_bytes());
        let mut ae = mp4a_entry(&esds, 48_000, 2);
        ae[18..20].copy_from_slice(&16u16.to_be_bytes());
        let aac = |ae: &[u8]| {
            parse_stsd(&[&[0u8; 4][..], &1u32.to_be_bytes(), &box_bytes(b"mp4a", ae)].concat())
                .unwrap()
        };
        let e = aac(&ae);
        assert_eq!((e.family, e.avg_bitrate, e.bit_depth), ("aac", 128_000, 16));
        ae.extend_from_slice(&btrt(96_000));
        assert_eq!(aac(&ae).avg_bitrate, 96_000, "a btrt wins over the esds");
        let mut ve = mp4v_stsd(None);
        ve.extend_from_slice(&btrt(2_500_000));
        let grown = (u32::from_be_bytes(ve[8..12].try_into().unwrap()) + 20).to_be_bytes();
        ve[8..12].copy_from_slice(&grown);
        let e = parse_stsd(&ve).unwrap();
        assert_eq!((e.avg_bitrate, e.bit_depth), (2_500_000, 0));
        assert_eq!(parse_stsd(&mp4v_stsd(None)).unwrap().avg_bitrate, 0, "no btrt");
        let twos = parse_stsd(&lpcm_stsd(48_000.0, 2, 24, 0x4)).unwrap();
        assert_eq!(twos.bit_depth, 24, "the v2 fields' depth");
        let cookie = [0u8, 0, 0x10, 0, 0, 0x18, 0x28, 0x0A, 0x0E, 2, 0, 0xFF];
        let alac = box_bytes(b"alac", &[&[0u8; 4][..], &cookie].concat());
        assert_eq!(parse_stsd(&audio_stsd(b"alac", 44_100, &alac)).unwrap().bit_depth, 24);
    }

    #[test]
    fn esds_malformed_degrades_to_bytes() {
        for bad in [
            &[0u8; 4][..],                          // FullBox head only, no descriptor
            &[0, 0, 0, 0, 0x03][..],                // tag with no size octet
            &[0, 0, 0, 0, 0x03, 0x80][..],          // dangling continuation bit
            &[0, 0, 0, 0, 0x03, 0x7F][..],          // size runs past the payload
            &[0, 0, 0, 0, 0x04, 0x02, 0x40, 0][..], // DecoderConfig without ES wrapper
        ] {
            let ae = mp4a_entry(bad, 48_000, 2);
            let mut stsd = vec![0u8; 4];
            stsd.extend_from_slice(&1u32.to_be_bytes());
            stsd.extend_from_slice(&box_bytes(b"mp4a", &ae));
            let entry = parse_stsd(&stsd).unwrap();
            assert_eq!(entry.family, "bytes", "bad esds {bad:02X?} must fall back");
            assert!(entry.config_record.is_empty());
        }
    }

    #[test]
    fn text_samples_give_their_cues() {
        let mut out: [core::ops::Range<usize>; MAX_CUES] = Default::default();
        let cue = |s: &[u8], k: &[u8; 4], out: &mut [core::ops::Range<usize>; MAX_CUES]| {
            let n = text_cues(*k, s, out);
            let mut vtt = Vec::new();
            out[..n]
                .iter()
                .map(|r| {
                    let text = match k {
                        b"wvtt" => {
                            vtt_cue(&s[r.clone()], &mut vtt);
                            &vtt[..]
                        }
                        _ => &s[r.clone()],
                    };
                    String::from_utf8_lossy(text).into_owned()
                })
                .collect::<Vec<_>>()
        };
        let mut tx3g = vec![0, 9];
        tx3g.extend_from_slice(b"first cue");
        tx3g.extend_from_slice(&box_bytes(b"styl", &[0, 0]));
        assert_eq!(cue(&tx3g, b"tx3g", &mut out), ["first cue"]);
        assert_eq!(cue(&tx3g, b"text", &mut out), ["first cue"]);
        assert!(cue(&[0, 0], b"tx3g", &mut out).is_empty(), "a gap");
        assert!(cue(&[0, 9, b'a'], b"tx3g", &mut out).is_empty(), "a length past the sample");
        assert!(cue(&[], b"tx3g", &mut out).is_empty());
        let vttc = |text: &str| {
            box_bytes(
                b"vttc",
                &[box_bytes(b"sttg", b"align:start"), box_bytes(b"payl", text.as_bytes())].concat(),
            )
        };
        let two = [vttc("one"), box_bytes(b"vtta", b"note"), vttc("two\nlines")].concat();
        assert_eq!(
            cue(&two, b"wvtt", &mut out),
            ["\nalign:start\none", "\nalign:start\ntwo\nlines"]
        );
        assert!(cue(&box_bytes(b"vtte", &[]), b"wvtt", &mut out).is_empty(), "a gap");
        let broken = [vttc("kept"), vec![0, 0, 0, 3, b'v', b't', b't', b'c']].concat();
        assert_eq!(cue(&broken, b"wvtt", &mut out), ["\nalign:start\nkept"]);
        let named =
            box_bytes(b"vttc", &[box_bytes(b"payl", b"hi"), box_bytes(b"iden", b"c1")].concat());
        assert_eq!(cue(&named, b"wvtt", &mut out), ["c1\n\nhi"], "its id, no settings");
        let silent =
            box_bytes(b"vttc", &[box_bytes(b"iden", b"c1"), box_bytes(b"payl", b"")].concat());
        assert!(cue(&silent, b"wvtt", &mut out).is_empty(), "no text, no cue");
        assert!(cue(b"anything", b"stpp", &mut out).is_empty(), "TTML is not read");
    }

    #[test]
    fn malformed_stsd_errors_not_panic() {
        assert!(parse_stsd(&[]).is_err());
        assert!(parse_stsd(&[0, 0, 0, 0, 0, 0, 0, 0]).is_err(), "entry_count 0");
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&[0, 0, 0, 8]); // a box header cut short
        assert!(parse_stsd(&stsd).is_err());
    }

    fn dvvc_body() -> Vec<u8> {
        let mut r = vec![0u8; 24];
        r[0] = 1;
        r[2..4].copy_from_slice(&(8u16 << 9 | 6 << 3 | 1 << 2 | 1).to_be_bytes());
        r[4] = 1 << 4;
        r
    }

    #[test]
    fn dolby_vision_entries_map_to_their_base_codec_and_state_the_record() {
        assert_eq!(family_for(*b"dvh1"), "h265/annexb");
        assert_eq!(family_for(*b"dvhe"), "h265/annexb");
        assert_eq!(family_for(*b"dva1"), "h264/annexb");
        assert_eq!(family_for(*b"dvav"), "h264/annexb");
        assert_eq!(family_for(*b"dav1"), "av1");
        let hvcc = {
            let mut h = vec![0u8; 23];
            h[0] = 1;
            h[21] = 0x03; // lengthSizeMinusOne 3
            h
        };
        let mut ve = vec![0u8; 78];
        ve[24..26].copy_from_slice(&1920u16.to_be_bytes());
        ve[26..28].copy_from_slice(&1080u16.to_be_bytes());
        ve.extend(box_bytes(b"hvcC", &hvcc));
        ve.extend(box_bytes(b"dvvC", &dvvc_body()));
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend(box_bytes(b"dvh1", &ve));
        let entry = parse_stsd(&stsd).unwrap();
        assert_eq!((entry.family, entry.width, entry.height), ("h265/annexb", 1920, 1080));
        assert!(
            matches!(entry.reframer, Reframer::Nal { length_size: 4 }),
            "length prefixed like hvc1"
        );
        let d = entry.colour.dovi.expect("the record");
        assert_eq!(
            (d.profile, d.level, d.rpu, d.el, d.bl, d.compat_id),
            (8, 6, true, false, true, 1)
        );
        for kind in [b"dvcC", b"dvwC"] {
            assert_eq!(visual_colour(&box_bytes(kind, &dvvc_body())).dovi, Some(d));
        }
        assert_eq!(
            visual_colour(&box_bytes(b"dvcC", &[1, 0])).dovi,
            None,
            "a short record states none"
        );
    }

    #[test]
    fn a_vpcc_states_the_depth_and_the_chroma_of_its_entry() {
        let of = |children: &[u8]| {
            let mut entry = vec![0u8; 78];
            entry.extend_from_slice(children);
            let entry = stsd_of(b"vp09", &entry);
            assert!(entry.config_record.is_empty(), "a vpcC is no CodecPrivate");
            (entry.family, entry.bit_depth, entry.chroma_format_idc)
        };
        for (depth, stated, idc) in [
            (8u8, 0u8, Some(1)),
            (10, 1, Some(1)),
            (12, 2, Some(2)),
            (10, 3, Some(3)),
            (8, 5, None),
        ] {
            let vpcc = [1, 0, 0, 0, 2, 10, depth << 4 | stated << 1, 9, 16, 9, 0, 0];
            let want = ("vp9", u32::from(depth), idc);
            assert_eq!(of(&box_bytes(b"vpcC", &vpcc)), want);
        }
        assert_eq!(of(&[]), ("vp9", 0, None), "no vpcC");
        let old = [0, 0, 0, 0, 2, 10, 10 << 4, 9, 16, 9, 0, 0];
        assert_eq!(of(&box_bytes(b"vpcC", &old)), ("vp9", 0, None), "another version's layout");
    }

    #[test]
    fn vpcc_and_av1c_state_their_colour_and_siting() {
        let vpcc = [1, 0, 0, 0, 2, 10, 10 << 4 | 1 << 1, 9, 16, 9, 0, 0];
        let c = visual_colour(&box_bytes(b"vpcC", &vpcc));
        assert_eq!(
            (c.matrix, c.transfer, c.primaries),
            (Some(Matrix::Bt2020), Some(TransferFn::Pq), Some(Primaries::Bt2020))
        );
        assert_eq!((c.range, c.chroma), (Some(Range::Limited), Some(ChromaSite::TopLeft)));
        let mut v = vpcc;
        v[6] = 10 << 4 | 1;
        let c = visual_colour(&box_bytes(b"vpcC", &v));
        assert_eq!((c.range, c.chroma), (Some(Range::Full), Some(ChromaSite::Left)));
        let colr = [b"nclx".as_slice(), &[0, 1, 0, 1, 0, 1, 0x80]].concat();
        let both = [box_bytes(b"colr", &colr), box_bytes(b"vpcC", &vpcc)].concat();
        assert_eq!(visual_colour(&both).matrix, Some(Matrix::Bt709));
        let c = visual_colour(&box_bytes(b"av1C", &[0x81, 0x08, 0x0E, 0x00]));
        assert_eq!(c.chroma, Some(ChromaSite::TopLeft));
    }

    fn box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn an_absurd_lpcm_channel_count_is_no_pcm_and_no_channels() {
        // 2^26 channels of 32 bits, the frame size overflowed u32 before.
        let e = parse_stsd(&lpcm_stsd(48_000.0, 1 << 26, 32, 0x4)).unwrap();
        assert_eq!((e.pcm, e.channels), (None, 0));
        let e = parse_stsd(&lpcm_stsd(48_000.0, 64, 32, 0x4)).unwrap();
        assert_eq!(e.pcm, Some(Pcm { sample: "s32", frame: 256 }));
    }

    /// A QTFF sound description, `version` 0, 1 or 2, the v0 channels and rate, then `children`.
    /// A v1 entry adds the 16 octets of packet fields, a v2 one the 36 octets from
    /// sizeOfStructOnly with the `v2` rate and channels, the v0 fields fixed at 3, 16, -2, 0, 1.0.
    fn qt_entry(version: u16, v0: (u16, u32), v2: (f64, u32), children: &[u8]) -> Vec<u8> {
        let mut ae = vec![0u8; 28];
        ae[8..10].copy_from_slice(&version.to_be_bytes());
        let (channels, rate16) = if version == 2 { (3, 0x0001_0000) } else { (v0.0, v0.1 << 16) };
        ae[16..18].copy_from_slice(&channels.to_be_bytes());
        ae[18..20].copy_from_slice(&16u16.to_be_bytes());
        if version == 2 {
            ae[20..22].copy_from_slice(&(-2i16).to_be_bytes());
        }
        ae[24..28].copy_from_slice(&rate16.to_be_bytes());
        match version {
            1 => {
                for v in [1024u32, 0, 0, 2] {
                    ae.extend_from_slice(&v.to_be_bytes());
                }
            }
            2 => {
                ae.extend_from_slice(&72u32.to_be_bytes());
                ae.extend_from_slice(&v2.0.to_be_bytes());
                for v in [v2.1, 0x7F00_0000, 0, 0, 0, 1024] {
                    ae.extend_from_slice(&v.to_be_bytes());
                }
            }
            _ => {}
        }
        ae.extend_from_slice(children);
        ae
    }

    /// A full 24 octet ALACSpecificConfig in its `alac` atom (Apple ALAC magic cookie).
    fn alac_atom(bits: u8, channels: u8, rate: u32) -> (Vec<u8>, Vec<u8>) {
        let mut cookie = vec![0u8; 24];
        cookie[..4].copy_from_slice(&4096u32.to_be_bytes());
        cookie[5] = bits;
        (cookie[6], cookie[7], cookie[8], cookie[9]) = (40, 10, 14, channels);
        cookie[10..12].copy_from_slice(&255u16.to_be_bytes());
        cookie[20..24].copy_from_slice(&rate.to_be_bytes());
        (box_bytes(b"alac", &[&[0u8; 4][..], &cookie].concat()), cookie)
    }

    /// QTFF `wave` as QuickTime and FFmpeg's mov muxer write it, `frma`, a 4 octet `mp4a`,
    /// the codec atom, an 8 octet terminator.
    fn wave_of(format: &[u8; 4], codec_atom: &[u8]) -> Vec<u8> {
        let inner = [
            box_bytes(b"frma", format),
            box_bytes(b"mp4a", &[0u8; 4]),
            codec_atom.to_vec(),
            box_bytes(&[0; 4], &[]),
        ]
        .concat();
        box_bytes(b"wave", &inner)
    }

    #[test]
    fn mp4a_takes_its_esds_from_a_quicktime_wave() {
        let asc = [0x12u8, 0x10]; // LC, 44.1 kHz, stereo
        let wave = wave_of(b"mp4a", &box_bytes(b"esds", &esds_body(0x40, &asc, true)));
        for version in [0u16, 1] {
            let e = stsd_of(b"mp4a", &qt_entry(version, (2, 44_100), (0.0, 0), &wave));
            assert_eq!(e.family, "aac", "v{version}");
            assert_eq!((e.sample_rate, e.channels), (44_100, 2), "v{version}");
            assert_eq!((&e.config_record[..], &e.codec_head[..]), (&asc[..], &asc[..]));
        }
        // a direct esds still wins over one in wave
        let direct = [box_bytes(b"esds", &esds_body(0x40, &[0x11, 0x90], false)), wave].concat();
        let e = stsd_of(b"mp4a", &qt_entry(1, (2, 48_000), (0.0, 0), &direct));
        assert_eq!(e.config_record, [0x11, 0x90]);
        // AC-3 in a .mov keeps its dac3 in wave too
        let wave = wave_of(b"ac-3", &box_bytes(b"dac3", &[0x10, 0x3D, 0xE0]));
        let e = stsd_of(b"ac-3", &qt_entry(1, (2, 48_000), (0.0, 0), &wave));
        assert_eq!((e.family, e.channels), ("ac3", 6));
        // a wave with no esds, or a broken one, stays bytes
        for bad in [wave_of(b"mp4a", &[]), box_bytes(b"wave", &[0, 0, 0, 0x7F, b'e'])] {
            let e = stsd_of(b"mp4a", &qt_entry(1, (2, 48_000), (0.0, 0), &bad));
            assert_eq!(e.family, "bytes");
        }
    }

    #[test]
    fn a_v2_sound_description_states_its_rate_and_channels_in_the_v2_fields() {
        // an ASC with a program config element leaves the channels to the entry
        let asc = [0x11u8, 0x80];
        let wave = wave_of(b"mp4a", &box_bytes(b"esds", &esds_body(0x40, &asc, false)));
        let e = stsd_of(b"mp4a", &qt_entry(2, (0, 0), (48_000.0, 2), &wave));
        assert_eq!((e.family, e.sample_rate, e.channels), ("aac", 48_000, 2));
        assert_eq!(e.config_record, asc);
        // a short cookie states no rate or channels, the v2 fields stand
        let short = box_bytes(b"alac", &[&[0u8; 4][..], &[0, 0, 0x10, 0, 0, 16]].concat());
        let e = stsd_of(b"alac", &qt_entry(2, (0, 0), (48_000.0, 2), &short));
        assert_eq!((e.family, e.sample_rate, e.channels, e.bit_depth), ("alac", 48_000, 2, 16));
        // a v2 entry cut inside its fixed fields states nothing, not 1 Hz and 3 channels
        let cut = qt_entry(2, (0, 0), (48_000.0, 2), &[]);
        let e = stsd_of(b"alac", &cut[..36]);
        assert_eq!((e.sample_rate, e.channels), (0, 0));
    }

    /// An `stsd` of `version` around an entry of `kind`.
    fn stsd_at(version: u8, kind: &[u8; 4], entry: &[u8], timescale: u32) -> SampleEntry {
        let stsd = [&[version, 0, 0, 0, 0, 0, 0, 1][..], &box_bytes(kind, entry)].concat();
        parse_stsd_at(&stsd, timescale).unwrap()
    }

    /// The `samplerate` of an entry is 16.16, a rate past 65535 is in the `srat` box of a version
    /// 1 entry (ISO/IEC 14496-12 12.2.3), whose children start where those of version 0 do.
    #[test]
    fn a_pcm_rate_past_the_16_16_field_is_the_one_srat_states() {
        let srat = |rate: u32| box_bytes(b"srat", &[&[0u8; 4][..], &rate.to_be_bytes()].concat());
        let pcmc = box_bytes(b"pcmC", &[0, 0, 0, 0, 1, 24]);
        let children = [srat(96_000), pcmc.clone()].concat();
        let entry = |version: u16, rate: u32, children: &[u8]| {
            let mut entry = qt_entry(0, (2, rate), (0.0, 0), children);
            entry[8..10].copy_from_slice(&version.to_be_bytes());
            entry
        };
        let want = ("audio/raw", 96_000, 2, Some(Pcm { sample: "s24", frame: 6 }));
        // as ffmpeg writes it, half the rate in the field, then as GStreamer and GPAC do
        for (version, field) in [(1, 48_000), (0, 0), (0, 96_000 & 0xFFFF)] {
            let e = stsd_at(version, b"ipcm", &entry(version.into(), field, &children), 96_000);
            assert_eq!((e.family, e.sample_rate, e.channels, e.pcm), want, "{version} {field}");
        }
        // no rate at all in srat leaves the field's
        let none = [srat(0), pcmc].concat();
        let e = stsd_at(1, b"ipcm", &entry(1, 48_000, &none), 48_000);
        assert_eq!((e.family, e.sample_rate), ("audio/raw", 48_000));
    }

    /// The version 1 entry of an `stsd` of version 1 is no longer than one of version 0. In an
    /// `stsd` of version 0 it is QuickTime's, 16 octets longer.
    #[test]
    fn a_version_1_entry_keeps_its_codec_head_in_either_stsd() {
        let streaminfo = [&[0u8, 0, 0, 0, 0x80, 0, 0, 34][..], &[7; 34]].concat();
        let dops = [0, 2, 1, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0];
        let read = |stsd: u8, kind: &[u8; 4], entry: &[u8]| {
            let e = stsd_at(stsd, kind, entry, 48_000);
            (e.family, e.config_record, e.codec_head, e.sample_rate, e.channels)
        };
        for (kind, family, child) in [
            (b"mp4a", "aac", box_bytes(b"esds", &esds_body(0x40, &[0x11, 0x90], false))),
            (b"fLaC", "flac", box_bytes(b"dfLa", &streaminfo)),
            (b"Opus", "opus", box_bytes(b"dOps", &dops)),
        ] {
            let plain = read(0, kind, &qt_entry(0, (2, 48_000), (0.0, 0), &child));
            assert!(plain.0 == family && !plain.1.is_empty(), "{family}");
            let mut iso = qt_entry(0, (2, 48_000), (0.0, 0), &child);
            iso[8..10].copy_from_slice(&1u16.to_be_bytes());
            assert_eq!(read(1, kind, &iso), plain);
            let quicktime = qt_entry(1, (2, 48_000), (0.0, 0), &child);
            assert_eq!(read(0, kind, &quicktime), plain);
        }
    }

    /// Without an `srat` the timescale of the track is the rate where the field holds its low 16
    /// bits or nothing, as qtmux writes a `sowt` entry.
    #[test]
    fn a_pcm_rate_cut_to_16_bits_is_the_timescale() {
        let rate_of = |field: u32, timescale: u32| {
            let e = stsd_at(0, b"sowt", &qt_entry(1, (2, field), (0.0, 0), &[]), timescale);
            (e.family, e.sample_rate)
        };
        assert_eq!(rate_of(96_000 & 0xFFFF, 96_000), ("audio/raw", 96_000));
        assert_eq!(rate_of(192_000 & 0xFFFF, 192_000), ("audio/raw", 192_000));
        assert_eq!(rate_of(0, 96_000), ("audio/raw", 96_000));
        assert_eq!(rate_of(48_000, 96_000), ("audio/raw", 48_000), "a rate of its own stands");
        assert_eq!(rate_of(44_100, 600), ("audio/raw", 44_100));
        assert_eq!(rate_of(0, 0), ("bytes", 0));
        assert_eq!(rate_of(0, u32::MAX), ("bytes", 0), "no rate");
    }

    #[test]
    fn an_aac_rate_past_the_16_16_field_is_the_one_its_config_states() {
        let of = |asc: &[u8], field: u32| {
            let esds = box_bytes(b"esds", &esds_body(0x40, asc, false));
            stsd_at(0, b"mp4a", &qt_entry(0, (2, field), (0.0, 0), &esds), 96_000).sample_rate
        };
        // LC, 96 kHz, stereo
        assert_eq!(of(&[0x10, 0x10], 96_000 & 0xFFFF), 96_000);
        assert_eq!(of(&[0x10, 0x10], 48_000), 96_000);
        // LC, 24 kHz, whose entry states the rate SBR told in band puts out
        assert_eq!(of(&[0x13, 0x10], 48_000), 48_000);
    }

    #[test]
    fn hi_res_alac_takes_rate_and_channels_from_its_cookie() {
        for rate in [96_000u32, 192_000] {
            let (atom, cookie) = alac_atom(24, 2, rate);
            // a v0 or v1 entry cannot hold the rate in 16.16
            for version in [0u16, 1] {
                let entry = qt_entry(version, (2, rate & 0xFFFF), (0.0, 0), &atom);
                let e = stsd_of(b"alac", &entry);
                assert_eq!((e.family, e.sample_rate, e.channels), ("alac", rate, 2), "v{version}");
                assert_eq!((e.bit_depth, &e.config_record[..]), (24, &cookie[..]));
                assert_eq!(e.codec_head, cookie);
            }
            let e = stsd_of(b"alac", &qt_entry(2, (0, 0), (f64::from(rate), 2), &atom));
            assert_eq!((e.sample_rate, e.channels), (rate, 2));
        }
        // the cookie wins when it disagrees with the entry, as FFmpeg's mov.c does
        let (atom, _) = alac_atom(16, 6, 48_000);
        let e = stsd_of(b"alac", &qt_entry(1, (2, 44_100), (0.0, 0), &atom));
        assert_eq!((e.sample_rate, e.channels), (48_000, 6));
        // QuickTime keeps the cookie in wave
        let (atom, cookie) = alac_atom(24, 2, 96_000);
        let e = stsd_of(b"alac", &qt_entry(1, (2, 0), (0.0, 0), &wave_of(b"alac", &atom)));
        assert_eq!((e.sample_rate, e.channels, &e.config_record[..]), (96_000, 2, &cookie[..]));
        // a cookie rate of 0 or a channel count past the cap leaves the entry's
        for (channels, rate) in [(0u8, 0u32), (65, 0), (255, u32::MAX)] {
            let (atom, _) = alac_atom(16, channels, rate);
            let e = stsd_of(b"alac", &qt_entry(0, (2, 44_100), (0.0, 0), &atom));
            assert_eq!((e.sample_rate, e.channels), (44_100, 2), "{channels} {rate}");
        }
    }

    #[test]
    fn hostile_v2_rate_and_channels_state_nothing() {
        let short = box_bytes(b"alac", &[0u8; 8]);
        for rate in [
            0.0,
            -0.0,
            -48_000.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
            0.5,
            1e300,
            f64::MAX,
        ] {
            for kind in [b"alac", b"mp4a"] {
                let e = stsd_of(kind, &qt_entry(2, (0, 0), (rate, 2), &short));
                assert_eq!((e.sample_rate, e.channels), (0, 2), "{rate}");
            }
        }
        for channels in [0u32, 65, 1 << 26, u32::MAX] {
            let e = stsd_of(b"alac", &qt_entry(2, (0, 0), (48_000.0, channels), &short));
            assert_eq!((e.sample_rate, e.channels), (48_000, 0), "{channels}");
        }
        let e = stsd_of(b"alac", &qt_entry(2, (0, 0), (48_000.0, 64), &short));
        assert_eq!(e.channels, 64, "the cap itself is taken");
    }

    /// A count past what a box holds, an index past the entries and a row of no samples cost
    /// nothing and turn to nothing.
    #[test]
    fn the_rows_of_an_stsc_name_the_entries_the_stsd_holds() {
        let entry = |rate: u16| {
            let mut body = vec![0u8; 28];
            body[7] = 1;
            body[16..18].copy_from_slice(&[0, 2]);
            body[24..26].copy_from_slice(&rate.to_be_bytes());
            [&36u32.to_be_bytes()[..], b"mp4a", &body].concat()
        };
        let stsd = |count: u32, entries: &[Vec<u8>]| {
            [&[0u8; 4][..], &count.to_be_bytes(), &entries.concat()].concat()
        };
        let stsc = |count: u32, rows: &[[u32; 3]]| {
            let rows: Vec<u8> = rows.as_flattened().iter().flat_map(|v| v.to_be_bytes()).collect();
            [&[0u8; 4][..], &count.to_be_bytes(), &rows].concat()
        };
        let read = |stsd: &[u8], stsc: &[u8]| {
            let found = described(stsd, Some(stsc), 0, &[]).unwrap();
            let rates: Vec<u32> = found.entries.iter().map(|entry| entry.sample_rate).collect();
            (rates, found.rows)
        };
        let two = [entry(8000), entry(16000)];
        let rows = [[1, 1, 2], [2, 1, 1], [3, 0, 2], [4, 1, 0], [5, 1, u32::MAX], [6, 1, 2]];
        assert_eq!(
            read(&stsd(u32::MAX, &two), &stsc(6, &rows)),
            (vec![16000, 8000], vec![0, 1, 1, 1, 1, 0])
        );
        assert_eq!(read(&stsd(2, &two), &stsc(1, &rows)), (vec![16000], vec![]));
        assert_eq!(read(&stsd(2, &two), &stsc(u32::MAX, &rows)), (vec![8000], vec![]));
        assert_eq!(read(&stsd(1, &two), &stsc(6, &rows)), (vec![8000], vec![]));
        let many = vec![[1, 1, MAX_ENTRIES as u32 + 1]];
        let full = vec![entry(8000); MAX_ENTRIES + 2];
        assert_eq!(read(&stsd(full.len() as u32, &full), &stsc(1, &many)).0, [8000]);
    }
}
