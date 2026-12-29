//! A media file as its tracks and packets, read once by our demuxers and once by ffprobe, and
//! where the two differ. Times are ns on the presentation timeline, both rounded down.

// Test setup, not an element hot path.
#![allow(dead_code, clippy::disallowed_methods, clippy::disallowed_types)]

pub mod play;

use std::path::Path;
use std::process::Command;

use profluens_containers::mkv::ebml::id;
use profluens_containers::mkv::{self, MatroskaReader, PTS_NONE};
use profluens_containers::mp4::{self, Mp4Reader, TrackKind};
use profluens_containers::retime::Order;
use profluens_video::color::{Range, StreamColor};

const NS: i128 = 1_000_000_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Packet {
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub lasts: Option<i64>,
    pub size: usize,
    pub crc: u32,
    /// The block it is of, for ffprobe's alone.
    pub at: Option<i64>,
    pub key: bool,
    /// Decoded and not shown.
    pub hidden: bool,
    /// Sound to drop at its end.
    pub discard: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
    Text,
    Other,
}

/// `default forced commentary hearing_impaired visual_impaired original descriptions`.
pub type Flags = [bool; 7];
pub const FLAGS: [&str; 7] = [
    "default",
    "forced",
    "comment",
    "hearing_impaired",
    "visual_impaired",
    "original",
    "descriptions",
];

/// One track, 0 and empty for what is not stated.
#[derive(Clone, Debug)]
pub struct Lane {
    /// The track ID of an MP4, 0 for a Matroska track, those pair by place.
    pub id: u64,
    pub kind: Kind,
    pub codec: String,
    pub rate: u32,
    pub channels: u32,
    pub size: (u32, u32),
    /// Pixel aspect, reduced.
    pub aspect: (u64, u64),
    /// Degrees clockwise.
    pub rotation: u32,
    pub language: String,
    /// Matrix, range, transfer and primaries by H.273.
    pub colour: [Option<u8>; 4],
    pub flags: Flags,
    pub lasts: Option<i64>,
    /// Its length grows with its fragments, `lasts` is the head's alone.
    pub fragmented: bool,
    /// The head states a colour and a range, so one missing is not the bitstream's alone.
    pub coloured: bool,
    pub ranged: bool,
    /// Sound cut ahead of its first shown sample.
    pub delay: i64,
    /// The coarsest tick either side counts this track in.
    pub tick: i64,
    /// Raw sound, cut in packets as each reader likes.
    pub pcm: bool,
    /// A Video for Windows track.
    pub vfw: bool,
    /// Its packets have the times they decode at and an element puts out those they show at.
    pub retimed: bool,
    pub packets: Vec<Packet>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Diff {
    pub track: usize,
    pub what: &'static str,
    pub packet: Option<usize>,
    /// How many packets of the track differ so.
    pub count: usize,
    pub ours: String,
    pub theirs: String,
}

impl std::fmt::Display for Diff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "track {} {}", self.track, self.what)?;
        if let Some(packet) = self.packet {
            write!(f, " packet {packet} (of {} that differ)", self.count)?;
        }
        write!(f, ", ours {} theirs {}", self.ours, self.theirs)
    }
}

fn crc_table() -> &'static [u32; 256] {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|at| {
            (0..8).fold(at as u32, |crc, _| (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg()))
        })
    })
}

/// CRC-32 as zlib has it, `av_hash`'s `CRC32`.
pub fn crc32(data: &[u8]) -> u32 {
    let table = crc_table();
    !data.iter().fold(!0, |crc, byte| table[((crc ^ *byte as u32) & 255) as usize] ^ (crc >> 8))
}

/// The CRC of what `packets` hold end to end.
fn joined(packets: &[Packet]) -> u32 {
    let table = crc_table();
    packets.iter().fold(0, |crc, packet| {
        let ahead = (0..packet.size).fold(crc, |crc, _| table[(crc & 255) as usize] ^ (crc >> 8));
        ahead ^ packet.crc
    })
}

fn reduced(one: u64, other: u64) -> (u64, u64) {
    let (mut high, mut low) = (one, other);
    while low != 0 {
        (high, low) = (low, high % low);
    }
    if one == 0 || other == 0 { (1, 1) } else { (one / high, other / high) }
}

fn holds(data: &[u8], name: &[u8]) -> bool {
    data.windows(name.len()).any(|at| at == name)
}

fn scaled(ticks: i64, num: i128, den: i128) -> i64 {
    (i128::from(ticks) * num * NS).div_euclid(den) as i64
}

/// Which demuxer takes `file`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Mkv,
    Mp4,
}

pub fn form(file: &[u8]) -> Form {
    if file.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) { Form::Mkv } else { Form::Mp4 }
}

fn codepoints(colour: &StreamColor) -> [Option<u8>; 4] {
    [
        colour.matrix.map(|matrix| matrix.to_h273()),
        colour.range.map(|range| u8::from(range == Range::Full)),
        colour.transfer.map(|transfer| transfer.to_h273()),
        colour.primaries.map(|primaries| primaries.to_h273()),
    ]
}

pub fn ours(file: &[u8]) -> Result<Vec<Lane>, String> {
    match form(file) {
        Form::Mkv => ours_mkv(file),
        Form::Mp4 => ours_mp4(file),
    }
}

/// Everything ahead of the first `mdat`, and the `moov` where that is behind it.
pub fn mp4_head(file: &[u8]) -> Vec<u8> {
    let (mut at, mut mdat, mut moov) = (0usize, None, None);
    while at + 8 <= file.len() && (mdat.is_none() || moov.is_none()) {
        let long = |from: usize| {
            file.get(from..from + 8).map(|b| u64::from_be_bytes(b.try_into().expect("8 octets")))
        };
        let size = match u32::from_be_bytes(file[at..at + 4].try_into().expect("4 octets")) {
            0 => (file.len() - at) as u64,
            1 => long(at + 8).unwrap_or(0),
            size => u64::from(size),
        };
        let end = at.saturating_add((size.max(8)).min(file.len() as u64) as usize).min(file.len());
        match &file[at + 4..at + 8] {
            b"mdat" if mdat.is_none() => mdat = Some(at),
            b"moov" => moov = Some(at..end),
            _ => {}
        }
        at = end;
    }
    let ahead = mdat.unwrap_or(file.len());
    let mut head = file[..ahead].to_vec();
    if let Some(moov) = moov.filter(|moov| moov.start >= ahead) {
        head.extend_from_slice(&file[moov]);
    }
    head
}

/// The `mfra` at the end of a fragmented file, empty without one.
pub fn mp4_mfra(file: &[u8]) -> &[u8] {
    let tail = &file[file.len().saturating_sub(16)..];
    let size = mp4::frag::mfra_size(tail).filter(|size| (16..=file.len() as u64).contains(size));
    size.map_or(&[], |size| &file[file.len() - size as usize..])
}

pub fn mp4_reader(file: &[u8]) -> Result<Mp4Reader, String> {
    let head = mp4_head(file);
    let reader = Mp4Reader::new(&head).map_err(|error| format!("{error}"))?;
    if !reader.is_fragmented() {
        return Ok(reader);
    }
    Mp4Reader::indexed(&head, mp4_mfra(file)).map_err(|error| format!("{error}"))
}

fn ours_mp4(file: &[u8]) -> Result<Vec<Lane>, String> {
    let mut reader = mp4_reader(file)?;
    let mut lanes: Vec<Lane> = Vec::new();
    let head = mp4_head(file);
    let (coloured, ranged) = (holds(&head, b"colr"), holds(&head, b"colrnclx"));
    let fragmented = reader.is_fragmented();
    for track in reader.tracks() {
        let entry = &track.entry;
        let tick = |ticks: i64| scaled(ticks, 1, i128::from(track.timescale.max(1)));
        let (kind, sound) = (track.kind(), track.kind() == TrackKind::Audio);
        let language = match track.language_tag.is_empty() {
            true => String::from_utf8_lossy(&track.language).into_owned(),
            false => track.language_tag.clone(),
        };
        let set = track.disposition;
        lanes.push(Lane {
            id: u64::from(track.track_id),
            kind: match kind {
                TrackKind::Video => Kind::Video,
                TrackKind::Audio => Kind::Audio,
                _ if track.is_text() => Kind::Text,
                _ => Kind::Other,
            },
            codec: track.family().to_owned(),
            rate: entry.sample_rate,
            channels: entry.channels,
            size: match entry.width {
                0 => (track.width, track.height),
                width => (width, entry.height),
            },
            aspect: reduced(u64::from(entry.par.0), u64::from(entry.par.1)),
            rotation: u32::from(track.rotation),
            language,
            colour: codepoints(&entry.colour),
            flags: [
                track.enabled,
                track.forced,
                set.commentary,
                set.hearing_impaired,
                set.visual_impaired,
                set.original,
                set.descriptions,
            ],
            lasts: (track.duration_ns != 0).then_some(track.duration_ns as i64),
            fragmented,
            coloured,
            ranged,
            delay: if sound { tick(track.delay_ticks()) } else { 0 },
            tick: tick(1),
            pcm: entry.pcm.is_some(),
            vfw: false,
            retimed: track.decode_timed,
            packets: Vec::new(),
        });
    }
    let scales: Vec<i128> =
        reader.tracks().iter().map(|t| i128::from(t.timescale.max(1))).collect();
    let mut keep = |sample: &Read<'_>| {
        let (lane, scale) = (&mut lanes[sample.track], scales[sample.track]);
        lane.packets.push(Packet {
            pts: Some(scaled(sample.pts, 1, scale)),
            dts: Some(scaled(sample.dts, 1, scale)),
            lasts: sample.span.map(|ticks| scaled(ticks, 1, scale)),
            size: sample.data.len(),
            crc: crc32(sample.data),
            at: None,
            key: sample.sync,
            hidden: sample.hidden,
            discard: 0,
        });
    };
    match goes_back(&reader) {
        true => read_back(&mut reader, file, &mut keep),
        // cut as a file read in chunks is
        false => read_on(&mut reader, file, 64 << 10, &mut keep)?,
    }
    Ok(lanes)
}

/// A sample a reader gave.
pub struct Read<'a> {
    pub track: usize,
    pub pts: i64,
    pub dts: i64,
    pub span: Option<i64>,
    pub sync: bool,
    pub hidden: bool,
    pub data: &'a [u8],
}

/// Whether edits show samples again, which only a source that reads ranges goes back for.
pub fn goes_back(reader: &Mp4Reader) -> bool {
    reader.tracks().iter().any(|track| track.goes_back)
}

/// The samples of `file` pushed in chunks of `size`.
pub fn read_on(
    reader: &mut Mp4Reader,
    file: &[u8],
    size: usize,
    keep: &mut dyn FnMut(&Read<'_>),
) -> Result<(), String> {
    let mut take = |reader: &mut Mp4Reader| {
        while let Some(sample) = reader.next_sample() {
            keep(&Read {
                track: sample.track_index,
                pts: sample.pts,
                dts: sample.dts,
                span: sample.span,
                sync: sample.sync,
                hidden: sample.hidden,
                data: sample.payload.data(),
            });
        }
    };
    for chunk in file.chunks(size.max(1)) {
        reader.push_bytes(chunk);
        take(reader);
    }
    reader.finish();
    take(reader);
    reader.take_error().map_or(Ok(()), |error| Err(format!("mid file {error}")))
}

/// The samples of `file` as one that reads ranges asks for them, those the file ends in left out.
pub fn read_back(reader: &mut Mp4Reader, file: &[u8], keep: &mut dyn FnMut(&Read<'_>)) {
    reader.pace(true);
    while let Some((id, sample)) = reader.next_wanted() {
        let from = sample.offset() as usize;
        let Some(data) = file.get(from..from + sample.size() as usize) else { continue };
        keep(&Read {
            track: sample.track(),
            pts: sample.pts(),
            dts: sample.dts(),
            span: reader.span_at(id),
            sync: sample.sync(),
            hidden: sample.hidden(),
            data,
        });
    }
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(8 + body.len() as u32).to_be_bytes()[..], kind, body].concat()
}

/// The boxes of `data` as their kinds and bodies.
fn boxes(mut data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let (head, rest) = data.split_at(8);
        let size = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize - 8;
        out.push((head[4..].try_into().unwrap(), &rest[..size]));
        data = &rest[size..];
    }
    out
}

/// `file` with the times of its samples those they decode at, no `ctts`, and each track shown from
/// its first sample on.
pub fn decode_timed(file: &[u8]) -> Vec<u8> {
    let mut out = file.to_vec();
    let names = |kind: &[u8; 4]| {
        let at = file.windows(4).enumerate().filter(move |(_, name)| *name == *kind);
        at.map(|(at, _)| at).collect::<Vec<_>>()
    };
    names(b"ctts").iter().for_each(|at| out[*at..at + 4].copy_from_slice(b"free"));
    names(b"elst").iter().for_each(|at| out[at + 16..at + 20].fill(0));
    out
}

fn body<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter().try_fold(data, |data, kind| {
        boxes(data).into_iter().find(|one| one.0 == **kind).map(|one| one.1)
    })
}

fn word(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
}

/// `file` with the edit lists of its tracks in place of theirs, each edit its length and media time
/// in ms, a media time below 0 an empty one and any other from where the track's own list starts.
/// A track with no list here keeps its own, one with a list lasts as long as it. The `moov` goes to
/// the end, so no offset moves.
pub fn edited(file: &[u8], lists: &[&[(u32, i64)]]) -> Vec<u8> {
    let at = file.windows(4).position(|kind| kind == b"moov").expect("a moov") - 4;
    let moov = &file[at + 8..at + word(file, at) as usize];
    let movie = u64::from(word(body(moov, &[b"mvhd"]).unwrap(), 12));
    let (mut lists, mut made) = (lists.iter(), Vec::new());
    for (kind, trak) in boxes(moov) {
        let list =
            if &kind == b"trak" { lists.next().filter(|list| !list.is_empty()) } else { None };
        let Some(list) = list else {
            made.extend(boxed(&kind, trak));
            continue;
        };
        let media = i64::from(word(body(trak, &[b"mdia", b"mdhd"]).unwrap(), 12));
        let own = body(trak, &[b"edts", b"elst"]).map_or(0, |elst| i64::from(word(elst, 12)));
        let mut elst = [0u32, list.len() as u32].map(u32::to_be_bytes).concat();
        for &(lasts, from) in *list {
            let from = if from < 0 { -1 } else { own + from * media / 1000 };
            let words = [(u64::from(lasts) * movie / 1000) as u32, from as u32, 0x1_0000];
            elst.extend(words.map(u32::to_be_bytes).concat());
        }
        let mut out = Vec::new();
        for (kind, inner) in boxes(trak).into_iter().filter(|one| &one.0 != b"edts") {
            let from = out.len();
            out.extend(boxed(&kind, inner));
            if &kind == b"tkhd" {
                let lasts: u32 = list.iter().map(|edit| edit.0).sum();
                let lasts = (u64::from(lasts) * movie / 1000) as u32;
                out[from + 28..from + 32].copy_from_slice(&lasts.to_be_bytes());
                out.extend(boxed(b"edts", &boxed(b"elst", &elst)));
            }
        }
        made.extend(boxed(b"trak", &out));
    }
    let mut out = [file, &boxed(b"moov", &made)].concat();
    out[at + 4..at + 8].copy_from_slice(b"free");
    out
}

fn ours_mkv(file: &[u8]) -> Result<Vec<Lane>, String> {
    let mut reader = MatroskaReader::new();
    let mut frames = Vec::new();
    for chunk in file.chunks(64 << 10) {
        reader.push(chunk).map_err(|error| format!("{error:?}"))?;
        while let Some(frame) = reader.next_frame() {
            frames.push(frame);
        }
    }
    reader.finish().map_err(|error| format!("{error:?}"))?;
    frames.extend(std::iter::from_fn(|| reader.next_frame()));
    let head = play::mkv_head(file)?.head;
    let file_lasts = reader.duration_ns().map(|ns| ns as i64);
    let mut lanes: Vec<Lane> = Vec::new();
    let numbers: Vec<u64> = reader.tracks().iter().map(|track| track.track_number).collect();
    for track in reader.tracks() {
        let family = mkv::track_family(track);
        let cropped = (
            track.pixel_width - (track.crop.left + track.crop.right),
            track.pixel_height - (track.crop.top + track.crop.bottom),
        );
        let shown = match (track.display_width, track.display_height) {
            (0, _) | (_, 0) => cropped,
            shown => shown,
        };
        let set = track.disposition;
        let rate = match (track.output_sampling_frequency, track.sampling_frequency) {
            (0.0, 0.0) if mkv::is_audio_family(family) => {
                f64::from(play::told_rate(file, track.track_number)?)
            }
            (0.0, rate) => rate,
            (rate, _) => rate,
        };
        lanes.push(Lane {
            id: 0,
            kind: match family {
                _ if mkv::is_video_family(family) => Kind::Video,
                _ if mkv::is_audio_family(family) => Kind::Audio,
                _ if family.starts_with("subtitle/") => Kind::Text,
                _ => Kind::Other,
            },
            codec: family.to_owned(),
            rate: rate as u32,
            channels: track.channels,
            size: (track.pixel_width, track.pixel_height),
            aspect: reduced(
                u64::from(shown.0) * u64::from(cropped.1),
                u64::from(shown.1) * u64::from(cropped.0),
            ),
            rotation: u32::from(track.rotation),
            language: track.language.clone(),
            colour: codepoints(&mkv::track_colour(track)),
            flags: [
                track.flag_default,
                track.flag_forced,
                set.commentary,
                set.hearing_impaired,
                set.visual_impaired,
                set.original,
                set.descriptions,
            ],
            lasts: file_lasts,
            fragmented: false,
            coloured: track.codec_id.starts_with("V_") && holds(&head, id::COLOUR),
            ranged: track.codec_id.starts_with("V_") && holds(&head, id::COLOUR_RANGE),
            delay: track.codec_delay_ns as i64,
            tick: reader.timestamp_scale() as i64,
            pcm: false,
            vfw: track.codec_id == "V_MS/VFW/FOURCC",
            retimed: track.codec_id == "V_MS/VFW/FOURCC" && Order::of(family).is_some(),
            packets: Vec::new(),
        });
    }
    for frame in frames {
        let Some(at) = numbers.iter().position(|number| *number == frame.track_number) else {
            continue;
        };
        let known = frame.pts_ns != PTS_NONE && !frame.early;
        lanes[at].packets.push(Packet {
            pts: known.then_some(frame.pts_ns as i64),
            dts: None,
            lasts: frame.duration_ns.map(|ns| ns as i64),
            size: frame.data.len(),
            crc: crc32(&frame.data),
            at: None,
            key: frame.keyframe,
            hidden: false,
            discard: frame.discard_ns as i64,
        });
    }
    Ok(lanes)
}

/// The value of `key` on a line of ffprobe's compact writer.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split('|')
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
        .filter(|value| *value != "N/A")
}

fn number(line: &str, key: &str) -> Option<i64> {
    field(line, key)?.parse().ok()
}

fn ratio(value: &str, by: char) -> Option<(i128, i128)> {
    let (one, other) = value.split_once(by)?;
    Some((one.parse().ok()?, other.parse().ok()?))
}

fn tool(name: &str) -> Command {
    let mut command = Command::new(name);
    command.env_remove("LD_LIBRARY_PATH").stdin(std::process::Stdio::null());
    command
}

pub fn have(name: &str) -> bool {
    tool(name).arg("-version").output().is_ok_and(|out| out.status.success())
}

pub fn ffmpeg(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = tool("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y"])
        .args(args)
        .output()
        .map_err(|error| error.to_string())?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
    }
}

/// `codec_name` as our family.
fn family(name: &str) -> &str {
    match name {
        "h264" => "h264/annexb",
        "hevc" => "h265/annexb",
        "mpeg4" => "mpeg4/asp",
        "mpeg2video" => "mpeg2",
        "mpeg1video" => "mpeg1",
        "mp1" | "mp2" | "mp3" => "mp3",
        "mov_text" | "subrip" => "subtitle/srt",
        "webvtt" => "subtitle/vtt",
        "ttml" => "subtitle/ttml",
        "ass" | "ssa" => "subtitle/ass",
        "hdmv_pgs_subtitle" => "subtitle/pgs",
        "dvd_subtitle" => "subtitle/vobsub",
        "dvb_subtitle" => "subtitle/dvb",
        name if name.starts_with("pcm_") => "audio/raw",
        name => name,
    }
}

fn h273(names: &[(u8, &str)], name: Option<&str>) -> Option<u8> {
    names.iter().find(|(_, known)| Some(*known) == name).map(|(code, _)| *code)
}

const MATRICES: &[(u8, &str)] = &[
    (0, "gbr"),
    (1, "bt709"),
    (4, "fcc"),
    (5, "bt470bg"),
    (6, "smpte170m"),
    (7, "smpte240m"),
    (8, "ycgco"),
    (9, "bt2020nc"),
    (10, "bt2020c"),
    (11, "smpte2085"),
    (12, "chroma-derived-nc"),
    (13, "chroma-derived-c"),
    (14, "ictcp"),
];
const TRANSFERS: &[(u8, &str)] = &[
    (1, "bt709"),
    (4, "bt470m"),
    (5, "bt470bg"),
    (6, "smpte170m"),
    (7, "smpte240m"),
    (8, "linear"),
    (9, "log100"),
    (10, "log316"),
    (11, "iec61966-2-4"),
    (12, "bt1361e"),
    (13, "iec61966-2-1"),
    (14, "bt2020-10"),
    (15, "bt2020-12"),
    (16, "smpte2084"),
    (17, "smpte428"),
    (18, "arib-std-b67"),
];
const PRIMARIES: &[(u8, &str)] = &[
    (1, "bt709"),
    (4, "bt470m"),
    (5, "bt470bg"),
    (6, "smpte170m"),
    (7, "smpte240m"),
    (8, "film"),
    (9, "bt2020"),
    (10, "smpte428"),
    (11, "smpte431"),
    (12, "smpte432"),
    (22, "ebu3213"),
];

/// The packets of stream `place` that hold a picture, by where they lie, and by the order their
/// pictures leave FFmpeg's decoder.
pub fn shown_order(path: &Path, place: usize) -> Result<(Vec<i64>, Vec<i64>), String> {
    let out = tool("ffprobe")
        .args(["-v", "error", "-fflags", "+nofillin+noparse", "-of", "compact"])
        .args(["-select_streams", &place.to_string()])
        .args(["-show_entries", "packet=pos,size:frame=pkt_pos"])
        .arg(path)
        .output()
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let of = |kind: &str, line: &&str| line.starts_with(kind) && number(line, "size") != Some(0);
    let packets = text.lines().filter(|line| of("packet|", line));
    let frames = text.lines().filter(|line| of("frame|", line));
    Ok((
        packets.filter_map(|line| number(line, "pos")).collect(),
        frames.filter_map(|line| number(line, "pkt_pos")).collect(),
    ))
}

/// The tracks and packets as FFmpeg's demuxer states them, no parser and no filled in stamps.
pub fn theirs(path: &Path) -> Result<Vec<Lane>, String> {
    let out = tool("ffprobe")
        .args(["-v", "error", "-fflags", "+nofillin+noparse", "-of", "compact"])
        .args(["-show_data_hash", "CRC32", "-show_streams", "-show_packets"])
        .arg(path)
        .output()
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let streams: Vec<&str> = text.lines().filter(|line| line.starts_with("stream|")).collect();
    if !out.status.success() || streams.is_empty() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let mut lanes = Vec::new();
    let mut places = Vec::new();
    for line in &streams {
        let base = field(line, "time_base").and_then(|base| ratio(base, '/')).unwrap_or((1, 1));
        let flag = |name: &str| number(line, &format!("disposition:{name}")) == Some(1);
        // covers and fonts, `Extras` and the tags hold those
        let attached = flag("attached_pic") || field(line, "codec_type") == Some("attachment");
        places.push((!attached).then_some((lanes.len(), base)));
        if attached {
            continue;
        }
        let name = field(line, "codec_name").unwrap_or("unknown");
        let id =
            field(line, "id").and_then(|id| u64::from_str_radix(id.strip_prefix("0x")?, 16).ok());
        let aspect = field(line, "sample_aspect_ratio").and_then(|aspect| ratio(aspect, ':'));
        let aspect = aspect.unwrap_or((1, 1));
        let turned = number(line, "side_datum/display_matrix:rotation").unwrap_or(0);
        let place = |key: &str| number(line, key).unwrap_or(0).max(0) as u32;
        lanes.push(Lane {
            id: id.unwrap_or(0),
            kind: match field(line, "codec_type") {
                Some("video") => Kind::Video,
                Some("audio") => Kind::Audio,
                Some("subtitle") => Kind::Text,
                _ => Kind::Other,
            },
            codec: family(name).to_owned(),
            rate: place("sample_rate"),
            channels: place("channels"),
            size: (place("width"), place("height")),
            aspect: reduced(aspect.0 as u64, aspect.1 as u64),
            rotation: (-turned).rem_euclid(360) as u32,
            language: field(line, "tag:language")
                .or_else(|| field(line, "tag:LANGUAGE"))
                .unwrap_or("und")
                .to_owned(),
            colour: [
                h273(MATRICES, field(line, "color_space")),
                h273(&[(0, "tv"), (1, "pc")], field(line, "color_range")),
                h273(TRANSFERS, field(line, "color_transfer")),
                h273(PRIMARIES, field(line, "color_primaries")),
            ],
            flags: FLAGS.map(flag),
            lasts: number(line, "duration_ts").map(|ticks| scaled(ticks, base.0, base.1)),
            fragmented: false,
            coloured: false,
            ranged: false,
            delay: 0,
            tick: scaled(1, base.0, base.1),
            pcm: name.starts_with("pcm_"),
            vfw: false,
            retimed: false,
            packets: Vec::new(),
        });
    }
    for line in text.lines().filter(|line| line.starts_with("packet|")) {
        let place = number(line, "stream_index").and_then(|at| places.get(at as usize)?.as_ref());
        let Some(&(lane, base)) = place else { continue };
        let lane: &mut Lane = &mut lanes[lane];
        let time = |key: &str| number(line, key).map(|ticks| scaled(ticks, base.0, base.1));
        let flags = field(line, "flags").unwrap_or("");
        let trim = |key: &str| {
            let samples = number(line, &format!("side_datum/skip_samples:{key}")).unwrap_or(0);
            scaled(samples, 1, i128::from(lane.rate.max(1)))
        };
        if lane.packets.is_empty() {
            lane.delay = trim("skip_samples");
        }
        let crc = field(line, "data_hash").and_then(|hash| hash.strip_prefix("CRC32:"));
        lane.packets.push(Packet {
            pts: time("pts"),
            dts: time("dts"),
            lasts: time("duration"),
            size: number(line, "size").unwrap_or(0) as usize,
            crc: crc.and_then(|crc| u32::from_str_radix(crc, 16).ok()).unwrap_or(0),
            at: number(line, "pos"),
            key: flags.contains('K'),
            hidden: flags.contains('D'),
            discard: trim("discard_padding"),
        });
    }
    Ok(lanes)
}

struct Diffs(Vec<Diff>);

impl Diffs {
    fn say(&mut self, track: usize, what: &'static str, ours: String, theirs: String) {
        if ours != theirs {
            self.0.push(Diff { track, what, packet: None, count: 1, ours, theirs });
        }
    }

    /// The first packet of a pairing that differs in `what`, and how many do.
    fn packets<T: std::fmt::Debug>(
        &mut self,
        track: usize,
        what: &'static str,
        pairs: &[(usize, &Packet, &Packet)],
        of: impl Fn(usize, &Packet, &Packet) -> Option<(T, T)>,
    ) {
        let mut wrong =
            pairs.iter().filter_map(|(at, one, other)| Some((*at, of(*at, one, other)?)));
        let Some((packet, (ours, theirs))) = wrong.next() else { return };
        self.0.push(Diff {
            track,
            what,
            packet: Some(packet),
            count: 1 + wrong.count(),
            ours: format!("{ours:?}"),
            theirs: format!("{theirs:?}"),
        });
    }
}

/// Pairs the packets of a track by their bytes, `None` for one the other side lacks.
fn paired<'a>(ours: &'a [Packet], theirs: &'a [Packet]) -> Vec<(usize, Option<usize>)> {
    let same = |one: &Packet, other: &Packet| (one.size, one.crc) == (other.size, other.crc);
    let mut taken = vec![false; ours.len()];
    let mut from = 0;
    let find = |(at, packet): (usize, &Packet)| {
        let ahead = (from..ours.len()).chain(0..from);
        let place = ahead.into_iter().find(|at| !taken[*at] && same(&ours[*at], packet));
        if let Some(place) = place {
            taken[place] = true;
            from = place + 1;
        }
        (at, place)
    };
    theirs.iter().enumerate().map(find).collect()
}

/// Where our tracks and theirs differ, a line for each field of a track.
pub fn compare(form: Form, ours: &[Lane], theirs: &[Lane]) -> Vec<Diff> {
    let mut diffs = Diffs(Vec::new());
    let alone = |id: u64| theirs.iter().filter(|lane| lane.id == id).count() == 1;
    for (place, lane) in theirs.iter().enumerate() {
        let own = match form {
            Form::Mp4 if !alone(lane.id) => ours.get(place),
            Form::Mkv => ours.get(place),
            Form::Mp4 => ours.iter().find(|own| own.id == lane.id),
        };
        // it has no samples and names no codec, there is nothing of it to lack
        if own.is_none() && lane.packets.is_empty() && lane.codec == "unknown" {
            continue;
        }
        let Some(own) = own else {
            diffs.say(
                place,
                "track missing",
                "none".into(),
                format!("{} {:?}", lane.codec, lane.kind),
            );
            continue;
        };
        lane_diffs(&mut diffs, form, place, own, lane);
    }
    // text ffmpeg has as chapters or data and tracks of no codec are not in its list
    let known = ours.iter().filter(|own| named(form, &own.codec)).count();
    if known > theirs.len() {
        diffs.say(theirs.len(), "tracks", known.to_string(), theirs.len().to_string());
    }
    diffs.0
}

/// Whether a demuxer names the codec. One it does not leaves as `bytes`, its entry's fields and
/// ffmpeg's rebuilt payloads (ProRes, WavPack) are then not held to anything.
fn named(form: Form, codec: &str) -> bool {
    match form {
        Form::Mkv => mkv::EMITS.contains(&codec),
        Form::Mp4 => mp4::EMITS.contains(&codec),
    }
}

fn lane_diffs(diffs: &mut Diffs, form: Form, at: usize, own: &Lane, lane: &Lane) {
    diffs.say(at, "language", own.language.clone(), lane.language.clone());
    for (side, name) in FLAGS.into_iter().enumerate() {
        diffs.say(at, name, own.flags[side].to_string(), lane.flags[side].to_string());
    }
    if named(form, &own.codec) || named(form, &lane.codec) {
        diffs.say(at, "codec", own.codec.clone(), lane.codec.clone());
        entry_diffs(diffs, at, own, lane);
        packet_diffs(diffs, form, at, own, lane);
    }
}

fn entry_diffs(diffs: &mut Diffs, at: usize, own: &Lane, lane: &Lane) {
    if lane.kind == Kind::Audio {
        // Opus decodes at 48 kHz whatever its entry says it was made of (RFC 7845 5.1)
        let rate = if lane.codec == "opus" { own.rate } else { lane.rate };
        diffs.say(at, "rate", own.rate.to_string(), rate.to_string());
        diffs.say(at, "channels", own.channels.to_string(), lane.channels.to_string());
        let slack = 2 * NS as i64 / i64::from(lane.rate.max(1));
        let first = lane.packets.first().and_then(|packet| packet.pts).unwrap_or(0);
        // ffmpeg names no samples to skip in a fragmented file or of Vorbis, its first stamp does
        let theirs = if own.fragmented || own.codec == "vorbis" {
            (-first).max(lane.delay)
        } else {
            lane.delay
        };
        // sound without priming declares only what the edit cuts of the sample it splits
        let split = own.pcm || own.codec == "alac";
        if !lane.packets.is_empty() && !split && (own.delay - theirs).abs() > slack {
            diffs.say(at, "delay", own.delay.to_string(), theirs.to_string());
        }
    }
    if lane.kind == Kind::Video {
        diffs.say(at, "size", format!("{:?}", own.size), format!("{:?}", lane.size));
        diffs.say(at, "aspect", format!("{:?}", own.aspect), format!("{:?}", lane.aspect));
        diffs.say(at, "rotation", own.rotation.to_string(), lane.rotation.to_string());
        for (what, side) in ["matrix", "range", "transfer", "primaries"].into_iter().zip(0..) {
            let (one, other) = (own.colour[side], lane.colour[side]);
            // ffprobe opens a decoder, so a colour only the bitstream states is in its answer
            if one.is_some() || if what == "range" { own.ranged } else { own.coloured } {
                diffs.say(at, what, format!("{one:?}"), format!("{other:?}"));
            }
        }
    }
    // Matroska states the length of the file alone
    if own.id != 0 && !own.fragmented {
        duration_diff(diffs, at, own, lane);
    }
}

/// Ours is where the track ends on the movie's timeline and at least the end of its last
/// picture, ffmpeg's the sum of its edits or of its `stts` as the file has them.
fn duration_diff(diffs: &mut Diffs, at: usize, own: &Lane, lane: &Lane) {
    let (ours, theirs) = (own.lasts.unwrap_or(0), lane.lasts.unwrap_or(0));
    let stamps = || own.packets.iter().filter(|packet| !packet.hidden);
    let first = stamps().filter_map(|packet| packet.pts).min().unwrap_or(0);
    let last = lane.packets.iter().filter_map(|packet| Some(packet.pts? + packet.lasts?)).max();
    // a movie tick is a millisecond in most files and a 600th in QuickTime's
    let near = |end: i64| (ours - end).abs() <= 2_000_000 + own.tick;
    // an edit of 0 runs to the end of the media, ffmpeg sums it as 0
    if theirs != 0 && !near(theirs) && !near(theirs + first) && !last.is_some_and(near) {
        diffs.say(at, "duration", format!("{:?}", own.lasts), format!("{:?}", lane.lasts));
    }
}

/// The packets a track shows. What only decodes before them is each reader's own, ffmpeg reads a
/// key unit or the sound ahead again for each edit and stamps it before the edit, we stamp it
/// where the edit starts (spec/mp4/NOTES.md).
fn shown(form: Form, lane: &Lane, fragmented: bool) -> Vec<Packet> {
    if form == Form::Mkv {
        // an AVI's encoder left empty chunks ahead of its first picture, no pad puts one out
        return lane.packets.iter().filter(|packet| packet.size > 0).cloned().collect();
    }
    let mut newest = i64::MIN;
    let keep = |packet: &&Packet| {
        let dts = packet.dts.unwrap_or(0);
        newest = newest.max(dts);
        // of a fragmented movie ffmpeg hides none ahead of the edit and any whose `trun` row
        // stands still, one behind another in decode time is an overlap
        let hidden = packet.hidden && !(fragmented && dts == newest);
        !hidden && !ahead(packet)
    };
    lane.packets.iter().filter(keep).cloned().collect()
}

/// It ends before the movie starts.
fn ahead(packet: &Packet) -> bool {
    let pts = packet.pts.unwrap_or(0);
    pts < 0 && pts + packet.lasts.unwrap_or(0) <= 0
}

fn packet_diffs(diffs: &mut Diffs, form: Form, at: usize, own: &Lane, lane: &Lane) {
    if own.pcm || lane.pcm {
        return pcm_diffs(diffs, at, own, lane);
    }
    let mut ours = shown(form, own, false);
    let mut theirs = shown(form, lane, own.fragmented);
    if own.vfw {
        // ffmpeg takes the one time a Block of such a track has for a dts, the reader for a pts
        theirs.iter_mut().for_each(|packet| packet.pts = packet.pts.or(packet.dts));
    }
    if own.kind == Kind::Text && form == Form::Mp4 {
        // ffmpeg discards the text up where an edit starts, 8.6.6 shows its media from there on
        let same = |one: &Packet, other: &Packet| {
            let (from, lasts) = (other.pts.unwrap_or(i64::MAX), other.lasts.unwrap_or(0));
            let up = one.pts.is_some_and(|pts| (from..=from.saturating_add(lasts)).contains(&pts));
            other.hidden && up && (one.size, one.crc) == (other.size, other.crc)
        };
        let theirs: Vec<usize> = paired(&ours, &theirs).iter().filter_map(|two| two.1).collect();
        let mut place = 0..;
        ours.retain(|one| {
            let known = place.next().is_some_and(|at| theirs.contains(&at));
            known || !lane.packets.iter().any(|other| same(one, other))
        });
    }
    // sound a decoder primes with stays ahead of the first edit
    let primes = own.kind == Kind::Audio && own.codec != "alac" && form == Form::Mp4;
    if primes && lane.packets.iter().any(ahead) {
        let first = |lane: &Lane| lane.packets.first().map(|packet| (packet.size, packet.crc));
        diffs.say(at, "priming", format!("{:x?}", first(own)), format!("{:x?}", first(lane)));
    }
    diffs.say(at, "count", ours.len().to_string(), theirs.len().to_string());
    let places = paired(&ours, &theirs);
    let lost: Vec<usize> = places.iter().filter(|(_, own)| own.is_none()).map(|p| p.0).collect();
    if let Some(first) = lost.first() {
        let packet = &theirs[*first];
        diffs.0.push(Diff {
            track: at,
            what: "payload",
            packet: Some(*first),
            count: lost.len(),
            ours: ours.get(*first).map_or("none".into(), |own| format!("{} octets", own.size)),
            theirs: format!("{} octets at {:?}", packet.size, packet.pts),
        });
    }
    let extra = ours.len() + lost.len() - theirs.len();
    diffs.say(at, "extra packets", extra.to_string(), "0".into());
    if !places.iter().filter_map(|place| place.1).is_sorted() {
        diffs.say(at, "order", "other".into(), "stored".into());
    }
    let pairs: Vec<(usize, &Packet, &Packet)> = places
        .iter()
        .filter_map(|(theirs_at, own)| Some((*theirs_at, &ours[(*own)?], &theirs[*theirs_at])))
        .collect();
    // ffmpeg counts a Matroska track in whole ticks and a laced frame from the one before, an
    // edit's bounds round to either side of a tick
    let laced =
        |at: usize| (1..=at).take_while(|back| theirs[at - back].at == theirs[at].at).count();
    let slack = |at: usize| match form {
        Form::Mkv => lane.tick.max(own.tick) * (1 + laced(at) as i64),
        Form::Mp4 => 1 + own.tick,
    };
    let pictures = own.fragmented && own.kind == Kind::Video;
    let off = |own: Option<i64>, their: Option<i64>, slack: i64| match (own, their) {
        (Some(one), Some(other)) => (one - other).abs() > slack,
        (one, other) => one != other,
    };
    let behind = ours.iter().filter_map(|packet| Some(packet.dts? - packet.pts?)).max();
    let behind = behind.unwrap_or(0).max(0);
    let first = ours.iter().filter_map(|packet| packet.pts).min().unwrap_or(0);
    let begun = theirs.iter().filter_map(|packet| packet.pts).min().unwrap_or(0);
    let lead = ours.iter().filter_map(|packet| Some(packet.pts? - packet.dts?)).max().unwrap_or(0);
    let edge = first - begun;
    let edge = if own.kind == Kind::Video && (0..=lead).contains(&edge) { edge } else { 0 };
    // A Matroska delay is told apart and the stamps stay as written, ffmpeg takes it off them.
    // ffmpeg moves decode times below offsets under 0, a fragment's stamps up by as much, and a
    // movie whose first picture is past its edit's start back to 0. 8.6.1.3 and 8.6.6 have none.
    let moves = match (form, own.fragmented) {
        (Form::Mkv, _) => [own.delay; 3],
        (Form::Mp4, true) => [0, -behind, 0],
        (Form::Mp4, false) => [0, edge, behind],
    };
    let moved = |what: &'static str, of: fn(&Packet) -> Option<i64>, diffs: &mut Diffs| {
        // the picture up as a fragmented movie's edit starts is stamped there, ffmpeg's before it
        let up = |other: &Packet| pictures && other.pts.is_some_and(|pts| pts < 0);
        let wrong = |by: i64| {
            pairs.iter().any(|(at, one, other)| {
                off(of(one).map(|t| t - by), of(other), slack(*at)) && !up(other)
            })
        };
        let sums = moves.iter().flat_map(|one| [*one, one + behind]);
        let by = moves.into_iter().chain(sums.take(if what == "dts" { 6 } else { 0 }));
        if by.into_iter().all(wrong) {
            let by = moves[0];
            diffs.packets(at, what, &pairs, |place, one, other| {
                let own = of(one).map(|time| time - by);
                (off(own, of(other), slack(place)) && !up(other)).then_some((own, of(other)))
            });
        }
    };
    moved("pts", |packet| packet.pts, diffs);
    if form == Form::Mp4 {
        moved("dts", |packet| packet.dts, diffs);
    }
    // An MP4 sound frame lasts what it decodes to, not the shorter end or the gap its table states
    let framed =
        form == Form::Mp4 && own.packets.windows(2).all(|two| two[0].lasts == two[1].lasts);
    if !framed {
        diffs.packets(at, "lasts", &pairs, |place, one, other| {
            // ffprobe prints none for a duration of 0
            let (own, their) = (one.lasts.unwrap_or(0), other.lasts.unwrap_or(0));
            (own != 0 && (own - their).abs() > slack(place)).then_some((own, their))
        });
    }
    // ffmpeg clears it on text shown while the text before is
    if own.kind != Kind::Text && lane.kind != Kind::Text {
        diffs.packets(at, "key", &pairs, |_, one, other| {
            (one.key != other.key).then_some((one.key, other.key))
        });
    }
    if form == Form::Mkv {
        let sample = NS as i64 / i64::from(lane.rate.max(1));
        // of Opus some ffmpeg count it in samples of the rate the track states, others of 48 kHz
        let stated = |ns: i64| ns * i64::from(lane.rate.max(1)) / i64::from(own.rate.max(1));
        diffs.packets(at, "discard", &pairs, |_, one, other| {
            let far = |theirs: i64| (one.discard - theirs).abs() > sample;
            let off = far(other.discard) && (own.codec != "opus" || far(stated(other.discard)));
            off.then_some((one.discard, other.discard))
        });
    }
}

/// Raw sound is any run of its samples, so its bytes are held to theirs end to end and the
/// stamps where both start a packet. We leave out whole packets ahead of the first edit
/// (`mp4::edit`), ffmpeg hides them.
fn pcm_diffs(diffs: &mut Diffs, at: usize, own: &Lane, lane: &Lane) {
    let ended = |packet: &&Packet| packet.pts.unwrap_or(0) + packet.lasts.unwrap_or(0) <= 0;
    let theirs = &lane.packets[lane.packets.iter().take_while(ended).count()..];
    let ours = &own.packets[own.packets.iter().take_while(ended).count()..];
    let total = |packets: &[Packet]| packets.iter().map(|packet| packet.size).sum::<usize>();
    diffs.say(at, "octets", total(ours).to_string(), total(theirs).to_string());
    diffs.say(at, "payload", format!("{:08x}", joined(ours)), format!("{:08x}", joined(theirs)));
    let starts = |packets: &[Packet]| {
        let next = |sum: &mut usize, packet: &Packet| {
            Some((std::mem::replace(sum, *sum + packet.size), packet.pts))
        };
        packets.iter().scan(0usize, next).collect::<Vec<_>>()
    };
    let one = starts(ours);
    for (octet, pts) in starts(theirs) {
        let Ok(place) = one.binary_search_by_key(&octet, |start| start.0) else { continue };
        let own_pts = one[place].1;
        let far = |(one, other): (i64, i64)| (one - other).abs() > 1 + own.tick;
        if own_pts.zip(pts).is_none_or(far) {
            let (ours, theirs) = (format!("{own_pts:?} at {octet}"), format!("{pts:?} at {octet}"));
            return diffs.say(at, "pcm pts", ours, theirs);
        }
    }
}
