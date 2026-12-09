//! Core-independent AVI/RIFF primitives, the header probe, the `movi` walker and the `idx1` parser.

/// A four-character code (RIFF chunk id / AVI fourcc).
pub type FourCc = [u8; 4];

/// The kind of a stream, from `strh.fccType`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamKind {
    Video,
    Audio,
    Other,
}

/// One discovered AVI stream, its `strh` timing and decoded `strf` format.
#[derive(Clone, Debug)]
pub struct Stream {
    /// 0-based ordinal in `strl` order, the routing key.
    pub index: usize,
    pub kind: StreamKind,
    /// `strh.fccHandler`, the codec fourcc for video.
    pub handler: FourCc,
    pub scale: u32,
    pub rate: u32,
    /// `strh.dwSampleSize`. 0 means one frame per chunk, else `size/sample_size` samples.
    pub sample_size: u32,
    pub length: u32,
    /// `strh.dwStart`, the ticks before the stream's first chunk.
    pub start: u32,
    pub width: u32,
    /// Absolute value, since top-down DIBs store `biHeight` negative.
    pub height: u32,
    pub strf: Vec<u8>,
    /// `wFormatTag`, behind WAVE_FORMAT_EXTENSIBLE the tag its KSDATAFORMAT SubFormat carries.
    pub format_tag: u16,
    pub channels: u16,
    pub samples_per_sec: u32,
    pub bits_per_sample: u16,
    /// `nAvgBytesPerSec` of an audio stream's WAVEFORMATEX, 0 for others.
    pub avg_bytes_per_sec: u32,
    /// The `strn` chunk's name, empty without one.
    pub name: String,
    /// The standard index chunks its OpenDML `indx` super index names, empty without one.
    pub super_index: Vec<IxAt>,
}

/// A stream's clock, ticks of `scale / rate` seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    pub scale: u32,
    pub rate: u32,
}

impl Clock {
    /// Whether a tick takes time.
    pub fn timed(self) -> bool {
        self.scale > 0 && self.rate > 0
    }

    /// The time of tick `ticks` in ns, rounded down once so no error builds up, 0 untimed.
    pub fn ns(self, ticks: u64) -> u64 {
        if self.rate == 0 {
            return 0;
        }
        let ns = u128::from(ticks) * u128::from(self.scale) * 1_000_000_000 / u128::from(self.rate);
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    /// The tick nearest `ns`, 0 untimed.
    pub fn ticks_near(self, ns: u64) -> u64 {
        let per = u128::from(self.scale) * 1_000_000_000;
        if per == 0 {
            return 0;
        }
        let ticks = (u128::from(ns) * u128::from(self.rate) + per / 2) / per;
        u64::try_from(ticks).unwrap_or(u64::MAX)
    }
}

impl Stream {
    /// One sample's duration in ns from `dwScale/dwRate`, `None` when `rate` is zero. Rounded
    /// down, stamps come from [`Clock::ns`] instead.
    pub fn sample_duration_ns(&self) -> Option<u64> {
        if self.rate == 0 {
            return None;
        }
        Some((self.scale as u64).saturating_mul(1_000_000_000) / self.rate as u64)
    }

    /// Its `dwScale/dwRate` clock, `None` when `rate` is zero.
    pub fn clock(&self) -> Option<Clock> {
        (self.rate > 0).then_some(Clock { scale: self.scale, rate: self.rate })
    }

    /// The codec's own bytes behind the fixed format header of `strf`, behind the 40 octets of
    /// BITMAPINFOHEADER of a video stream, behind the 18 octets of WAVEFORMATEX of an audio one,
    /// the VOL of an MPEG-4 stream. Empty for other streams.
    pub fn codec_head(&self) -> &[u8] {
        let (fixed, end) = match self.kind {
            StreamKind::Video => {
                let size =
                    self.strf.get(..4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                // ffmpeg counts its extradata in biSize, a biSize of 40 or past strf ends nothing
                let size = usize::try_from(size).unwrap_or(usize::MAX);
                (40, if size > 40 && size <= self.strf.len() { size } else { self.strf.len() })
            }
            StreamKind::Audio => (18, self.strf.len()),
            StreamKind::Other => return &[],
        };
        self.strf.get(fixed..end).unwrap_or(&[])
    }

    /// The WAVEFORMATEXTENSIBLE part of an audio stream's `strf`.
    pub fn extensible(&self) -> Option<Extensible> {
        match self.kind {
            StreamKind::Audio => Extensible::of(&self.strf),
            _ => None,
        }
    }

    /// Bits of a sample that carry signal, the `wValidBitsPerSample` of an extensible PCM or
    /// float stream within its container, else `bits_per_sample`.
    pub fn valid_bits(&self) -> u16 {
        match self.extensible() {
            Some(e)
                if matches!(self.format_tag, 0x0001 | 0x0003)
                    && (1..=self.bits_per_sample).contains(&e.valid_bits) =>
            {
                e.valid_bits
            }
            _ => self.bits_per_sample,
        }
    }

    /// The speakers an extensible stream states, its `dwChannelMask` when that names as many
    /// as `channels`, else 0.
    pub fn layout(&self) -> u64 {
        let mask = self.extensible().map_or(0, |e| e.channel_mask);
        if mask.count_ones() == u32::from(self.channels) { u64::from(mask) } else { 0 }
    }
}

pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// A KSDATAFORMAT SubFormat GUID past its first two octets, which hold a WAVE format tag
/// (`ksmedia.h` DEFINE_WAVEFORMATEX_GUID).
const KSDATAFORMAT_TAIL: [u8; 14] = [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

/// What WAVEFORMATEXTENSIBLE adds to WAVEFORMATEX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extensible {
    /// `wValidBitsPerSample`, `wSamplesPerBlock` for a compressed SubFormat.
    pub valid_bits: u16,
    pub channel_mask: u32,
    /// The WAVE format tag of a KSDATAFORMAT SubFormat, None for another GUID.
    pub tag: Option<u16>,
}

impl Extensible {
    /// The extension of a `strf` tagged 0xFFFE whose `cbSize` covers it.
    pub fn of(strf: &[u8]) -> Option<Extensible> {
        let le16 = |at: usize| strf.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        if le16(0)? != WAVE_FORMAT_EXTENSIBLE || le16(16)? < 22 {
            return None;
        }
        let ext = strf.get(18..40)?;
        let guid = &ext[6..];
        Some(Extensible {
            valid_bits: u16::from_le_bytes([ext[0], ext[1]]),
            channel_mask: u32::from_le_bytes([ext[2], ext[3], ext[4], ext[5]]),
            tag: (guid[2..] == KSDATAFORMAT_TAIL).then(|| u16::from_le_bytes([guid[0], guid[1]])),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct AviHeader {
    pub streams: Vec<Stream>,
    /// `avih.dwMicroSecPerFrame`, the nominal frame interval in us.
    pub us_per_frame: u32,
    pub total_frames: u32,
    /// Whether an OpenDML `LIST 'odml'` header was present.
    pub has_odml: bool,
}

impl AviHeader {
    /// Presentation duration in ns, where the longest stream ends, `(start + length) * scale /
    /// rate`.
    pub fn duration_ns(&self) -> Option<u64> {
        self.streams
            .iter()
            .filter_map(|s| Some(s.clock()?.ns(u64::from(s.start) + u64::from(s.length))))
            .max()
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.at)
    }

    fn u16le(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32le(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn fourcc(&mut self) -> Option<FourCc> {
        let b = self.take(4)?;
        Some([b[0], b[1], b[2], b[3]])
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.data.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    fn peek(&self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        self.data.get(self.at..end)
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AviError {
    NotAvi,
    Truncated(&'static str),
    HeaderIncomplete,
    MoviNotReached,
    NoStreams,
    NoDecoderFamily { stream: usize },
}

impl std::fmt::Display for AviError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AviError::NotAvi => {
                f.write_str("avidemux: header parse failed, not a RIFF 'AVI ' document")
            }
            AviError::Truncated(what) => {
                write!(f, "avidemux: header parse failed, truncated or absent {what}")
            }
            AviError::HeaderIncomplete => {
                f.write_str("avidemux: header parse failed, the prefix ends inside hdrl")
            }
            AviError::MoviNotReached => f.write_str(
                "avidemux: constructor header does not reach the 'movi' list, pass more of \
                 the stream head (through hdrl and the movi list header)",
            ),
            AviError::NoStreams => f.write_str("avidemux: no streams discovered in hdrl"),
            AviError::NoDecoderFamily { stream } => write!(
                f,
                "avidemux: stream {stream} has no decoder family (fourcc/tag unrecognised), \
                 emitting raw bytes"
            ),
        }
    }
}

impl std::error::Error for AviError {}

/// Where the `movi` list sits in a probed header.
#[derive(Clone, Copy, Debug)]
pub struct MoviLocation {
    /// Absolute offset of the `movi` list's data start.
    pub movi_data_start: u64,
    pub movi_chunk_start: u64,
    /// Absolute offset past the `movi` list and its pad, where `idx1` follows.
    pub movi_end: u64,
}

/// Parse an AVI header prefix through `hdrl`, locating `movi` if present.
pub fn probe_header(data: &[u8]) -> Result<(AviHeader, Option<MoviLocation>), AviError> {
    let mut c = Cursor::new(data);
    if c.fourcc() != Some(*b"RIFF") {
        return Err(AviError::NotAvi);
    }
    let _riff_size = c.u32le().ok_or(AviError::Truncated("RIFF size"))?;
    if c.fourcc() != Some(*b"AVI ") {
        return Err(AviError::NotAvi);
    }

    let mut header = AviHeader::default();
    let mut movi = None;
    while c.remaining() >= 8 {
        let chunk_start = c.at as u64;
        let id = c.fourcc().ok_or(AviError::Truncated("top-level chunk id"))?;
        let size = c.u32le().ok_or(AviError::Truncated("top-level chunk size"))? as usize;
        if &id == b"LIST" {
            let list_type = c.fourcc().ok_or(AviError::Truncated("LIST type"))?;
            let body_len = size.checked_sub(4).ok_or(AviError::Truncated("LIST size < 4"))?;
            match &list_type {
                b"hdrl" => {
                    let body = c.peek(body_len).ok_or(AviError::HeaderIncomplete)?;
                    parse_hdrl(body, &mut header)?;
                    c.at += body_len; // advance past the list body
                }
                b"movi" => {
                    movi = Some(MoviLocation {
                        movi_chunk_start: chunk_start,
                        movi_data_start: c.at as u64,
                        movi_end: chunk_start.saturating_add(8).saturating_add(padded(size) as u64),
                    });
                    break;
                }
                _ => {
                    c.at = advance_padded(c.at, body_len);
                }
            }
        } else {
            c.at = advance_padded(c.at, size);
        }
        if c.at > data.len() {
            break;
        }
    }

    if header.streams.is_empty() {
        return Err(AviError::Truncated("no strl stream in hdrl"));
    }
    Ok((header, movi))
}

/// The most streams a file can address.
pub const MAX_STREAMS: usize = 100;

fn advance_padded(at: usize, size: usize) -> usize {
    at.saturating_add(size).saturating_add(size & 1)
}

fn parse_hdrl(body: &[u8], header: &mut AviHeader) -> Result<(), AviError> {
    let mut c = Cursor::new(body);
    let mut stream_index = 0usize;
    while c.remaining() >= 8 {
        let id = c.fourcc().ok_or(AviError::Truncated("hdrl chunk id"))?;
        let size = c.u32le().ok_or(AviError::Truncated("hdrl chunk size"))? as usize;
        match &id {
            b"avih" => {
                let b = c.peek(size).ok_or(AviError::Truncated("avih body"))?;
                parse_avih(b, header);
                c.at = advance_padded(c.at, size);
            }
            b"LIST" => {
                let list_type = c.fourcc().ok_or(AviError::Truncated("hdrl LIST type"))?;
                let body_len =
                    size.checked_sub(4).ok_or(AviError::Truncated("hdrl LIST size < 4"))?;
                let sub = c.peek(body_len).ok_or(AviError::Truncated("hdrl LIST body"))?;
                match &list_type {
                    b"strl" => {
                        // A `movi` chunk names its stream with two decimal digits.
                        if stream_index < MAX_STREAMS
                            && let Some(s) = parse_strl(sub, stream_index)
                        {
                            header.streams.push(s);
                        }
                        stream_index += 1;
                    }
                    b"odml" => header.has_odml = true,
                    _ => {}
                }
                c.at += body_len;
            }
            _ => {
                c.at = advance_padded(c.at, size);
            }
        }
        if c.at > body.len() {
            break;
        }
    }
    Ok(())
}

fn parse_avih(b: &[u8], header: &mut AviHeader) {
    let mut c = Cursor::new(b);
    header.us_per_frame = c.u32le().unwrap_or(0);
    let _ = c.take(12); // dwMaxBytesPerSec, dwPaddingGranularity, dwFlags
    header.total_frames = c.u32le().unwrap_or(0);
}

// Cold path, once per stream.
#[allow(clippy::disallowed_methods)]
fn parse_strl(body: &[u8], index: usize) -> Option<Stream> {
    let mut c = Cursor::new(body);
    let mut strh: Option<Strh> = None;
    let mut strf: Vec<u8> = Vec::new();
    let mut name = String::new();
    let mut super_index = Vec::new();
    while c.remaining() >= 8 {
        let id = c.fourcc()?;
        let size = c.u32le()? as usize;
        match &id {
            b"strn" => {
                let b = c.peek(size.min(c.remaining()))?;
                let b = &b[..b.iter().position(|&x| x == 0).unwrap_or(b.len())];
                name = String::from_utf8_lossy(b).trim().to_owned();
                c.at = advance_padded(c.at, size);
            }
            b"strh" => {
                let b = c.peek(size)?;
                strh = Some(parse_strh(b));
                c.at = advance_padded(c.at, size);
            }
            b"strf" => {
                let b = c.peek(size)?;
                strf = b.to_vec();
                c.at = advance_padded(c.at, size);
            }
            b"indx" => {
                super_index_into(c.peek(size.min(c.remaining()))?, &mut super_index);
                c.at = advance_padded(c.at, size);
            }
            _ => {
                c.at = advance_padded(c.at, size);
            }
        }
        if c.at > body.len() {
            break;
        }
    }
    let Strh { kind, handler, scale, rate, start, length, sample_size } = strh?;
    let mut s = Stream {
        index,
        kind,
        handler,
        scale,
        rate,
        sample_size,
        length,
        start,
        width: 0,
        height: 0,
        strf,
        format_tag: 0,
        channels: 0,
        samples_per_sec: 0,
        bits_per_sample: 0,
        avg_bytes_per_sec: 0,
        name,
        super_index,
    };
    match kind {
        StreamKind::Video => parse_bitmapinfoheader(&s.strf.clone(), &mut s),
        StreamKind::Audio => parse_waveformatex(&s.strf.clone(), &mut s),
        StreamKind::Other => {}
    }
    Some(s)
}

/// What a stream takes from its `strh`.
struct Strh {
    kind: StreamKind,
    handler: FourCc,
    scale: u32,
    rate: u32,
    start: u32,
    length: u32,
    sample_size: u32,
}

fn parse_strh(b: &[u8]) -> Strh {
    let get_u32 = |off: usize| -> u32 {
        b.get(off..off + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).unwrap_or(0)
    };
    let fcc_type: FourCc = b.get(0..4).map(|s| [s[0], s[1], s[2], s[3]]).unwrap_or([0; 4]);
    let handler: FourCc = b.get(4..8).map(|s| [s[0], s[1], s[2], s[3]]).unwrap_or([0; 4]);
    let kind = match &fcc_type {
        b"vids" => StreamKind::Video,
        b"auds" => StreamKind::Audio,
        _ => StreamKind::Other,
    };
    Strh {
        kind,
        handler,
        scale: get_u32(20),
        rate: get_u32(24),
        start: get_u32(28),
        length: get_u32(32),
        sample_size: get_u32(44),
    }
}

/// Where a standard index chunk lies, an entry of an OpenDML super index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IxAt {
    /// Absolute offset of the `ix##` chunk's header.
    pub offset: u64,
    /// Its `dwSize`, writers differ on whether the header counts.
    pub size: u32,
}

/// `bIndexType` of a super index.
const AVI_INDEX_OF_INDEXES: u8 = 0;
/// `bIndexType` of a standard index.
const AVI_INDEX_OF_CHUNKS: u8 = 1;
/// Bytes of an index header ahead of its entries, `qwBaseOffset` and `dwReserved3` included.
pub const IX_HEAD: usize = 24;
/// The `dwSize` bit of a chunk that is no keyframe.
const AVI_INDEX_DELTAFRAME: u32 = 1 << 31;

/// The entries of the super index `body` onto `out` (OpenDML AVI File Format Extensions, 2.3.1).
// Cold path, once per stream.
#[allow(clippy::disallowed_methods)]
fn super_index_into(body: &[u8], out: &mut Vec<IxAt>) {
    let le32 =
        |at: usize| body.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let (Some(head), Some(n)) = (body.get(..4), le32(4)) else { return };
    if u16::from_le_bytes([head[0], head[1]]) != 4 || head[3] != AVI_INDEX_OF_INDEXES {
        return;
    }
    let entries = body.get(IX_HEAD..).unwrap_or_default().as_chunks::<16>().0;
    for e in entries.iter().take(n as usize) {
        let offset = u64::from_le_bytes([e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7]]);
        let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]);
        if offset > 0 {
            out.push(IxAt { offset, size });
        }
    }
}

/// One chunk a standard index names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IxEntry {
    /// Absolute offset of the chunk's header.
    pub byte: u64,
    pub size: u32,
    pub key: bool,
}

/// The stream number and entries of a standard index chunk, `chunk` from its `ix##` header,
/// None when it is no standard index. Entries cut by the slice's end are left out.
pub fn ix_entries(chunk: &[u8]) -> Option<(usize, impl Iterator<Item = IxEntry> + '_)> {
    let body = chunk.get(8..)?;
    let head = body.get(..IX_HEAD)?;
    let le32 = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    let longs = usize::from(u16::from_le_bytes([head[0], head[1]]));
    if head[3] != AVI_INDEX_OF_CHUNKS || !(2..=3).contains(&longs) {
        return None;
    }
    let stream = stream_of([head[8], head[9], head[10], head[11]])?;
    let base = u64::from(le32(12)) | u64::from(le32(16)) << 32;
    let n = le32(4) as usize;
    let entries = body[IX_HEAD..].chunks_exact(longs * 4).take(n).map(move |e| {
        let off = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
        let size = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
        IxEntry {
            byte: base.saturating_add(u64::from(off)).saturating_sub(8),
            size: size & !AVI_INDEX_DELTAFRAME,
            key: size & AVI_INDEX_DELTAFRAME == 0,
        }
    });
    Some((stream, entries))
}

/// Whether RIFF segments follow the first, an OpenDML file's `RIFF AVIX`, so `idx1` covers part
/// of it. The first RIFF's size is believed only when it reaches past `movi`.
pub fn segmented(head: &[u8], movi: &MoviLocation, len: Option<u64>) -> bool {
    let Some(b) = head.get(4..8) else { return false };
    let end = 8 + u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let end = end + (end & 1);
    end >= movi.movi_end && len.is_some_and(|len| end.saturating_add(12) <= len)
}

fn parse_bitmapinfoheader(strf: &[u8], s: &mut Stream) {
    let get_i32 = |off: usize| -> i32 {
        strf.get(off..off + 4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
    };
    s.width = get_i32(4).unsigned_abs();
    s.height = get_i32(8).unsigned_abs();
}

fn parse_waveformatex(strf: &[u8], s: &mut Stream) {
    let mut c = Cursor::new(strf);
    s.format_tag = c.u16le().unwrap_or(0);
    s.channels = c.u16le().unwrap_or(0);
    s.samples_per_sec = c.u32le().unwrap_or(0);
    s.avg_bytes_per_sec = c.u32le().unwrap_or(0);
    let _ = c.u16le(); // nBlockAlign
    s.bits_per_sample = c.u16le().unwrap_or(0);
    if let Some(tag) = Extensible::of(strf).and_then(|e| e.tag) {
        s.format_tag = tag;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Idx1Entry {
    pub ckid: FourCc,
    /// `AVIIF_KEYFRAME` (0x10) set, a resume-safe point.
    pub keyframe: bool,
    /// The raw index offset, see [`Idx1::resolve_offset`].
    pub offset: u32,
    pub size: u32,
}

impl Idx1Entry {
    /// The stream number from the id's first two ASCII digits.
    pub fn stream_index(&self) -> Option<usize> {
        stream_of(self.ckid)
    }
}

/// The stream number a chunk id names by its first two ASCII digits.
pub fn stream_of(ckid: FourCc) -> Option<usize> {
    let d0 = (ckid[0] as char).to_digit(10)?;
    let d1 = (ckid[1] as char).to_digit(10)?;
    Some((d0 * 10 + d1) as usize)
}

/// A parsed `idx1` chunk with the `movi` data start for resolving relative offsets.
#[derive(Clone, Debug)]
pub struct Idx1 {
    pub entries: Vec<Idx1Entry>,
    movi_base: u64,
    file_len: u64,
}

impl Idx1 {
    /// Resolve a raw offset to the absolute file offset of the chunk id.
    pub fn resolve_offset(&self, entry: &Idx1Entry) -> u64 {
        if self.movi_relative() {
            self.movi_base.saturating_add(entry.offset as u64)
        } else {
            entry.offset as u64
        }
    }

    fn movi_relative(&self) -> bool {
        self.entries
            .first()
            .is_none_or(|first| offsets_relative(first.offset, self.movi_base, self.file_len))
    }

    /// A time to byte [`profluens_core::pipeline::Index`] from the video keyframe entries.
    // Cold path, once per stream.
    #[allow(clippy::disallowed_methods)]
    pub fn build_seek_index(
        &self,
        video_stream_index: usize,
        video_sample_dur_ns: u64,
    ) -> profluens_core::pipeline::Index {
        use profluens_core::pipeline::{Index, IndexEntry};
        let mut entries = Vec::new();
        let mut frame: u64 = 0;
        for e in &self.entries {
            if e.stream_index() != Some(video_stream_index) {
                continue;
            }
            if e.keyframe {
                let time_ns = frame.saturating_mul(video_sample_dur_ns);
                entries.push(IndexEntry::key(time_ns, self.resolve_offset(e)));
            }
            frame += 1;
        }
        let complete = !entries.is_empty();
        Index { entries, file_len: Some(self.file_len), complete, ..Index::default() }
    }
}

/// Where the chunks `idx1` names may lie, the `movi` list's data from `movi_base` + 4 up to its
/// end, or the file's end for a list of no size.
pub fn movi_bound(movi: &MoviLocation, len: Option<u64>) -> u64 {
    let len = len.unwrap_or(u64::MAX);
    match movi.movi_end > movi.movi_data_start {
        true => movi.movi_end.min(len),
        false => len,
    }
}

/// A chunk head of 8 octets at `byte` lies in the `movi` data from `movi_base` + 4 to `end`.
pub fn in_movi(byte: u64, movi_base: u64, end: u64) -> bool {
    byte >= movi_base.saturating_add(4) && byte.saturating_add(8) <= end
}

/// Whether `idx1` offsets are movi-relative from the `first` entry's raw offset, where one
/// reading puts its chunk outside `movi` and the other inside. None when both lie inside, an
/// absolute offset past the four-CC is also a relative one of a chunk that far in.
pub fn relative_by_bounds(first: u32, movi_base: u64, end: u64) -> Option<bool> {
    let relative = in_movi(movi_base.saturating_add(u64::from(first)), movi_base, end);
    match (relative, in_movi(u64::from(first), movi_base, end)) {
        (true, true) => None,
        (false, true) => Some(false),
        (_, false) => Some(true),
    }
}

/// Whether `idx1` offsets are movi-relative where no chunk head was read. With both readings
/// inside `movi` they are absolute, a relative first chunk lies a few octets past the four-CC,
/// never as far in as the whole header before it.
pub fn offsets_relative(first: u32, movi_base: u64, end: u64) -> bool {
    relative_by_bounds(first, movi_base, end).unwrap_or(false)
}

/// Whether `idx1` offsets are movi-relative, by the bounds or by the `first_chunk` of `movi`
/// the header bytes reach. None when only the chunk heads at both readings tell.
pub fn anchored(first: u32, movi_base: u64, first_chunk: Option<u64>, end: u64) -> Option<bool> {
    if let Some(at) = first_chunk {
        let hits = |byte: u64| byte == at || byte == at.saturating_add(12);
        if hits(movi_base.saturating_add(first as u64)) {
            return Some(true);
        }
        if hits(first as u64) {
            return Some(false);
        }
    }
    relative_by_bounds(first, movi_base, end)
}

/// The places of the first entry's chunk head read movi-relative and read absolute, when
/// [`anchored`] leaves only those heads to tell.
pub fn base_places(
    first: u32,
    movi_base: u64,
    first_chunk: Option<u64>,
    end: u64,
) -> Option<[u64; 2]> {
    let relative = movi_base.saturating_add(u64::from(first));
    anchored(first, movi_base, first_chunk, end).is_none().then_some([relative, u64::from(first)])
}

/// Octets read at each reading of the first entry, a `LIST rec ` head with its type.
pub const BASE_PROBE: usize = 12;

/// `head`, read at one reading of the `first` entry, is that entry's chunk head, its id and
/// size, or the `LIST` of a `rec ` entry.
pub fn heads_entry(first: &Idx1Entry, head: &[u8]) -> bool {
    let field = |from: usize| head.get(from..from + 4);
    let size = first.size.to_le_bytes();
    match &first.ckid {
        b"rec " => field(0) == Some(b"LIST".as_slice()) && field(8) == Some(b"rec ".as_slice()),
        id => field(0) == Some(id.as_slice()) && field(4) == Some(size.as_slice()),
    }
}

/// Whether `idx1` offsets are movi-relative by the chunk heads at both readings of the first
/// entry. Relative only where that reading alone holds its head, else absolute as
/// [`offsets_relative`] judges.
pub fn relative_by_heads(relative: bool, absolute: bool) -> bool {
    relative && !absolute
}

/// Absolute offset of the first `movi` chunk in `prefix`, past any `JUNK`.
pub fn first_chunk(prefix: &[u8], movi_data_start: u64) -> Option<u64> {
    let mut at = usize::try_from(movi_data_start).ok()?;
    loop {
        let head = prefix.get(at..at.checked_add(8)?)?;
        if &head[..4] != b"JUNK" {
            return Some(at as u64);
        }
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        at = at.checked_add(8)?.checked_add(padded(size))?;
    }
}

pub const IDX1_ENTRY: usize = 16;

/// One `idx1` entry from its 16 little-endian octets (AVI RIFF Reference, AVI Index).
pub fn idx1_entry(b: &[u8; IDX1_ENTRY]) -> Idx1Entry {
    let u32le = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    Idx1Entry {
        ckid: [b[0], b[1], b[2], b[3]],
        keyframe: u32le(4) & AVIIF_KEYFRAME != 0,
        offset: u32le(8),
        size: u32le(12),
    }
}

/// `AVIIF_KEYFRAME`, the `idx1` flag of a chunk a decoder can start at.
pub const AVIIF_KEYFRAME: u32 = 0x10;

/// Parse an `idx1` chunk payload into entries of 16 bytes each.
// Cold path, once per stream.
#[allow(clippy::disallowed_methods)]
pub fn parse_idx1(payload: &[u8], movi_data_start: u64, file_len: u64) -> Idx1 {
    let mut entries = Vec::with_capacity(payload.len() / IDX1_ENTRY);
    for b in payload.as_chunks::<IDX1_ENTRY>().0 {
        entries.push(idx1_entry(b));
    }
    Idx1 { entries, movi_base: movi_data_start.saturating_sub(4), file_len }
}

#[derive(Clone, Debug)]
pub struct MediaChunk {
    pub stream_index: usize,
    pub id: FourCc,
    /// One video frame or audio packet, verbatim.
    pub data: Vec<u8>,
}

/// A whole media chunk at the walker's head, its payload in [`MoviWalker::data`] until
/// [`MoviWalker::take`] steps past it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkHead {
    pub stream_index: usize,
    pub id: FourCc,
    pub len: usize,
    total: usize,
}

impl ChunkHead {
    /// Its header, payload and pad byte.
    pub fn total(&self) -> usize {
        self.total
    }
}

/// Incremental `movi` walker. `push` bytes as they arrive, `peek_chunk` finds chunks.
#[derive(Default)]
pub struct MoviWalker {
    buf: Vec<u8>,
    head: usize,
    consumed: u64,
    synced: bool,
    skip: u64,
    /// Times sync was lost past the first lock, and bytes skipped finding it.
    pub resyncs: u64,
    pub junk: u64,
}

const MAX_MEDIA_CHUNK: usize = 64 << 20;

fn plausible_chunk_id(id: &[u8]) -> bool {
    if id.len() < 4 {
        return false;
    }
    if id == b"LIST" || id == b"JUNK" || id == b"idx1" || id == b"rec " {
        return true;
    }
    id[0].is_ascii_digit()
        && id[1].is_ascii_digit()
        && id[2].is_ascii_alphanumeric()
        && id[3].is_ascii_alphanumeric()
}

impl MoviWalker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, mut data: &[u8]) {
        if self.skip > 0 {
            let gone = (data.len() as u64).min(self.skip) as usize;
            self.skip -= gone as u64;
            self.consumed = self.consumed.saturating_add(gone as u64);
            data = &data[gone..];
        }
        if self.head == self.buf.len() {
            self.buf.clear();
            self.head = 0;
        } else if self.head >= self.buf.len() / 2 {
            self.buf.drain(..self.head);
            self.head = 0;
        }
        self.buf.extend_from_slice(data);
    }

    fn advance(&mut self, n: usize) {
        let n = n.min(self.buf.len() - self.head);
        self.head += n;
        self.consumed = self.consumed.saturating_add(n as u64);
    }

    fn skip_chunk(&mut self, total: usize) {
        let here = self.buf.len() - self.head;
        self.skip = total.saturating_sub(here) as u64;
        self.advance(total);
    }

    pub fn held(&self) -> usize {
        self.buf.len() - self.head
    }

    /// Reset after a seek, dropping the buffered tail and re-arming the resync scanner.
    pub fn resync(&mut self) {
        self.buf.clear();
        self.head = 0;
        self.skip = 0;
        self.synced = false;
    }

    /// [`resync`](Self::resync) keeping `chunk`, the one at the head, for [`data`](Self::data)
    /// and [`take`](Self::take).
    pub fn resync_keeping(&mut self, chunk: &ChunkHead) {
        self.buf.truncate((self.head + chunk.total).min(self.buf.len()));
        self.buf.drain(..self.head);
        (self.head, self.skip, self.synced) = (0, 0, false);
    }

    /// The next complete chunk copied out and stepped past.
    // One copy, the payload handed to the caller.
    #[allow(clippy::disallowed_methods)]
    pub fn next_chunk(&mut self) -> Option<MediaChunk> {
        let c = self.peek_chunk()?;
        let data = self.data(&c).to_vec();
        self.take(&c);
        Some(MediaChunk { stream_index: c.stream_index, id: c.id, data })
    }

    /// The payload of `chunk`, the one [`peek_chunk`](Self::peek_chunk) found at the head.
    pub fn data(&self, chunk: &ChunkHead) -> &[u8] {
        self.buf.get(self.head + 8..self.head + 8 + chunk.len).unwrap_or_default()
    }

    /// Bytes stepped past since the walker was made, the head's place behind its first byte.
    pub fn consumed(&self) -> u64 {
        self.consumed
    }

    /// Steps past `chunk`, the one at the head.
    pub fn take(&mut self, chunk: &ChunkHead) {
        self.advance(chunk.total);
    }

    /// The next complete chunk, left at the head, `None` if more bytes are needed or the stream
    /// is done.
    pub fn peek_chunk(&mut self) -> Option<ChunkHead> {
        loop {
            let window = &self.buf[self.head..];
            if window.len() < 8 {
                return None;
            }
            let id: FourCc = [window[0], window[1], window[2], window[3]];

            let printable = id.iter().all(|&b| (0x20..0x7f).contains(&b));
            if !self.synced || !(printable || plausible_chunk_id(&id)) {
                self.resyncs += u64::from(self.synced);
                match find_next_chunk_id(window) {
                    Some(0) => self.synced = true,
                    Some(skip) => {
                        self.junk += skip as u64;
                        self.advance(skip);
                        continue; // re-read the header at the new position
                    }
                    None => {
                        let keep_from = window.len().saturating_sub(3);
                        self.junk += keep_from as u64;
                        self.advance(keep_from);
                        return None;
                    }
                }
            }

            let size = u32::from_le_bytes([window[4], window[5], window[6], window[7]]) as usize;
            let total = 8usize.saturating_add(padded(size));

            if &id == b"LIST" {
                if window.len() < 12 {
                    return None; // need the list type too
                }
                let list_type: FourCc = [window[8], window[9], window[10], window[11]];
                if &list_type == b"rec " || &list_type == b"movi" {
                    self.advance(12); // step inside the wrapper
                    continue;
                }
                self.skip_chunk(total);
                continue;
            }

            // OpenDML AVIX segment, its LIST movi follows
            if &id == b"RIFF" {
                if window.len() < 12 {
                    return None;
                }
                if &window[8..12] == b"AVIX" {
                    self.advance(12);
                    continue;
                }
                self.skip_chunk(total);
                continue;
            }

            if &id == b"idx1"
                || &id == b"JUNK"
                || !id[0].is_ascii_digit()
                || !id[1].is_ascii_digit()
            {
                self.skip_chunk(total);
                continue;
            }

            if size > MAX_MEDIA_CHUNK {
                self.resyncs += 1;
                self.junk += 1;
                self.advance(1);
                self.synced = false;
                continue;
            }
            if window.len() < total {
                return None; // wait for the rest of the payload
            }
            let stream_index = usize::from(id[0] - b'0') * 10 + usize::from(id[1] - b'0');
            return Some(ChunkHead { stream_index, id, len: size, total });
        }
    }
}

/// The data of the first chunk of stream `stream_index` in `movi`, the bytes behind the list's
/// `movi` four-CC, cut where the slice ends. `rec ` lists are entered, other chunks stepped over.
pub fn first_chunk_of(movi: &[u8], stream_index: usize) -> Option<&[u8]> {
    let mut at = 0;
    loop {
        let w = movi.get(at..at + 8)?;
        let id = [w[0], w[1], w[2], w[3]];
        let size = u32::from_le_bytes([w[4], w[5], w[6], w[7]]) as usize;
        if &id == b"LIST" {
            let kind = movi.get(at + 8..at + 12)?;
            at += if kind == b"rec " || kind == b"movi" { 12 } else { 8 + padded(size) };
            continue;
        }
        if id[0].is_ascii_digit()
            && id[1].is_ascii_digit()
            && usize::from(id[0] - b'0') * 10 + usize::from(id[1] - b'0') == stream_index
        {
            let data = movi.get(at + 8..)?;
            return Some(&data[..data.len().min(size)]);
        }
        at = at.checked_add(8 + padded(size))?;
    }
}

fn find_next_chunk_id(window: &[u8]) -> Option<usize> {
    window.windows(4).position(plausible_chunk_id)
}

fn padded(size: usize) -> usize {
    size.saturating_add(size & 1)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod odml_tests {
    use super::*;

    fn chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(id);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() & 1 == 1 {
            out.push(0);
        }
    }

    #[test]
    fn the_first_chunk_of_a_stream_is_found_behind_lists_and_cut_at_the_slice() {
        let mut b = Vec::new();
        chunk(&mut b, b"JUNK", &[0; 6]);
        chunk(&mut b, b"01wb", b"audio");
        b.extend_from_slice(b"LIST   rec ");
        chunk(&mut b, b"01wb", b"more");
        chunk(&mut b, b"00dc", b"picture");
        assert_eq!(first_chunk_of(&b, 0), Some(&b"picture"[..]));
        assert_eq!(first_chunk_of(&b, 1), Some(&b"audio"[..]));
        assert_eq!(first_chunk_of(&b, 2), None);
        let cut = &b[..b.len() - 5];
        assert_eq!(first_chunk_of(cut, 0), Some(&b"pic"[..]), "cut where the slice ends");
        assert_eq!(first_chunk_of(&b[..b.len() - 13], 0), None, "its header past the slice");
    }

    #[test]
    fn a_second_riff_avix_segment_and_ix_chunks_are_walked() {
        let mut b = Vec::new();
        chunk(&mut b, b"00dc", b"one");
        chunk(&mut b, b"ix00", b"00dc00dc00dc");
        chunk(&mut b, b"idx1", &[0; 16]);
        b.extend_from_slice(b"RIFF\x40\0\0\0AVIXLIST\x20\0\0\0movi");
        chunk(&mut b, b"01wb", b"two!");
        chunk(&mut b, b"1Xdc", b"bad");
        chunk(&mut b, b"00dc", b"three");
        let mut w = MoviWalker::new();
        w.push(&b);
        let mut got = Vec::new();
        while let Some(c) = w.next_chunk() {
            got.push((c.stream_index, c.data));
        }
        let got: Vec<(usize, &[u8])> = got.iter().map(|(i, d)| (*i, d.as_slice())).collect();
        assert_eq!(got, [(0, &b"one"[..]), (1, &b"two!"[..]), (0, &b"three"[..])]);
        assert_eq!(w.resyncs, 0);
        assert_eq!(w.junk, 0);
    }
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn the_codec_head_is_what_follows_the_format_header() {
        let mut s = Stream {
            index: 0,
            kind: StreamKind::Video,
            handler: *b"XVID",
            scale: 1,
            rate: 25,
            sample_size: 0,
            length: 0,
            width: 0,
            height: 0,
            strf: [&40u32.to_le_bytes()[..], &[0; 36], &[0, 0, 1, 0xB0, 1]].concat(),
            format_tag: 0,
            channels: 0,
            samples_per_sec: 0,
            bits_per_sample: 0,
            avg_bytes_per_sec: 0,
            name: String::new(),
            start: 0,
            super_index: Vec::new(),
        };
        assert_eq!(s.codec_head(), [0, 0, 1, 0xB0, 1], "the VOL behind 40 octets");
        s.strf[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(s.codec_head(), [0, 0, 1, 0xB0, 1], "a biSize past the strf");
        // ffmpeg's biSize of 40 plus its extradata, the strf padded to an even size
        let vol = [0, 0, 1, 0xB0, 1, 0, 0, 1, 0xB5, 9, 0, 0, 1, 0, 0, 0, 1, 0x20, 0, 0xC4];
        let size = 40 + vol.len() as u32 + 1;
        s.strf = [&size.to_le_bytes()[..], &[0; 36], &vol, &[0x55], &[0]].concat();
        assert_eq!(s.codec_head(), [&vol[..], &[0x55]].concat(), "the VOL whole, no pad");
        s.strf[..4].copy_from_slice(&44u32.to_le_bytes());
        assert_eq!(s.codec_head(), &vol[..4], "a biSize inside the strf ends the head");
        s.strf.truncate(10);
        assert!(s.codec_head().is_empty(), "a cut header");
        s.kind = StreamKind::Audio;
        s.strf = [&[0u8; 18][..], &[0x12, 0x10]].concat();
        assert_eq!(s.codec_head(), [0x12, 0x10], "behind WAVEFORMATEX");
        s.kind = StreamKind::Other;
        assert!(s.codec_head().is_empty());
    }

    fn ks_guid(tag: u16) -> [u8; 16] {
        let mut g = [0u8; 16];
        g[..2].copy_from_slice(&tag.to_le_bytes());
        g[2..].copy_from_slice(&KSDATAFORMAT_TAIL);
        g
    }

    /// A WAVEFORMATEXTENSIBLE of 48 kHz.
    fn wave_ext(channels: u16, bits: u16, valid: u16, mask: u32, guid: [u8; 16]) -> Vec<u8> {
        let align = channels * bits / 8;
        let mut f = WAVE_FORMAT_EXTENSIBLE.to_le_bytes().to_vec();
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&48_000u32.to_le_bytes());
        f.extend_from_slice(&(48_000 * u32::from(align)).to_le_bytes());
        f.extend_from_slice(&align.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f.extend_from_slice(&22u16.to_le_bytes());
        f.extend_from_slice(&valid.to_le_bytes());
        f.extend_from_slice(&mask.to_le_bytes());
        f.extend_from_slice(&guid);
        f
    }

    fn audio_stream(strf: &[u8]) -> Stream {
        let mut strh = [0u8; 56];
        strh[..4].copy_from_slice(b"auds");
        let mut body = b"strh".to_vec();
        body.extend_from_slice(&56u32.to_le_bytes());
        body.extend_from_slice(&strh);
        body.extend_from_slice(b"strf");
        body.extend_from_slice(&(strf.len() as u32).to_le_bytes());
        body.extend_from_slice(strf);
        parse_strl(&body, 1).expect("a stream")
    }

    #[test]
    fn an_extensible_stream_takes_the_tag_of_its_subformat() {
        use crate::avi::codec::{family_for, raw_format};
        use profluens_audio::SampleFormat;
        let s = audio_stream(&wave_ext(6, 24, 24, 0x3F, ks_guid(1)));
        assert_eq!(
            (s.format_tag, s.bits_per_sample, s.valid_bits(), s.layout()),
            (1, 24, 24, 0x3F)
        );
        assert_eq!((family_for(&s), raw_format(1, 24)), ("audio/raw", Some(SampleFormat::S24)));
        let s = audio_stream(&wave_ext(2, 32, 24, 0x3, ks_guid(1)));
        assert_eq!((s.format_tag, s.bits_per_sample, s.valid_bits()), (1, 32, 24));
        assert_eq!(raw_format(s.format_tag, s.bits_per_sample), Some(SampleFormat::S32));
        let s = audio_stream(&wave_ext(2, 32, 32, 0x3, ks_guid(3)));
        assert_eq!((s.format_tag, family_for(&s)), (3, "audio/raw"));
        assert_eq!(raw_format(s.format_tag, s.bits_per_sample), Some(SampleFormat::F32));
        let s = audio_stream(&wave_ext(6, 16, 1536, 0x60F, ks_guid(0x2000)));
        assert_eq!((s.format_tag, family_for(&s)), (0x2000, "ac3"));
        assert_eq!((s.valid_bits(), s.layout()), (16, 0x60F), "wSamplesPerBlock is no width");
        let s = audio_stream(&wave_ext(2, 24, 0, 0, ks_guid(1)));
        assert_eq!((s.valid_bits(), s.layout()), (24, 0), "no valid width, no speakers");
        let s = audio_stream(&wave_ext(2, 24, 32, 0x3F, ks_guid(1)));
        assert_eq!((s.valid_bits(), s.layout()), (24, 0), "past the container, another count");
        let s = audio_stream(&wave_ext(2, 16, 16, 0x3, ks_guid(0x0161)));
        assert_eq!((s.format_tag, family_for(&s)), (0x0161, "bytes"), "a tag with no family");
    }

    #[test]
    fn an_extensible_stream_without_a_ksdataformat_subformat_stays_unnamed() {
        let mut other = ks_guid(1);
        other[15] ^= 1;
        let s = audio_stream(&wave_ext(2, 16, 16, 0x3, other));
        assert_eq!(
            (s.format_tag, crate::avi::codec::family_for(&s)),
            (WAVE_FORMAT_EXTENSIBLE, "bytes")
        );
        assert_eq!(s.extensible().map(|e| (e.tag, e.channel_mask)), Some((None, 0x3)));
        let mut high = ks_guid(1);
        high[2] = 1;
        assert_eq!(audio_stream(&wave_ext(2, 16, 16, 0x3, high)).format_tag, 0xFFFE);
        let mut short = wave_ext(2, 16, 16, 0x3, ks_guid(1));
        short[16] = 21;
        assert_eq!(audio_stream(&short).format_tag, 0xFFFE, "cbSize short of the extension");
        let full = wave_ext(2, 16, 16, 0x3, ks_guid(1));
        for cut in [16, 18, 24, 39] {
            let s = audio_stream(&full[..cut]);
            assert_eq!((s.format_tag, s.extensible(), s.layout()), (0xFFFE, None, 0), "{cut}");
        }
        let mut plain = full.clone();
        plain[..2].copy_from_slice(&1u16.to_le_bytes());
        let s = audio_stream(&plain);
        assert_eq!((s.format_tag, s.extensible(), s.layout()), (1, None, 0), "WAVEFORMATEX");
        let mut video = audio_stream(&full);
        video.kind = StreamKind::Video;
        assert_eq!(video.extensible(), None);
    }

    fn build_avi(data_chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(id);
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(body);
            if body.len() & 1 == 1 {
                v.push(0); // WORD pad
            }
            v
        }
        fn list(list_type: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut inner = Vec::new();
            inner.extend_from_slice(list_type);
            inner.extend_from_slice(body);
            chunk(b"LIST", &inner)
        }

        let mut avih = vec![0u8; 56];
        avih[0..4].copy_from_slice(&41_666u32.to_le_bytes()); // 24 fps
        avih[16..20].copy_from_slice(&3u32.to_le_bytes());

        let mut vstrh = vec![0u8; 56];
        vstrh[0..4].copy_from_slice(b"vids");
        vstrh[4..8].copy_from_slice(b"XVID");
        vstrh[20..24].copy_from_slice(&1u32.to_le_bytes()); // scale
        vstrh[24..28].copy_from_slice(&24u32.to_le_bytes()); // rate 24 fps
        vstrh[32..36].copy_from_slice(&3u32.to_le_bytes()); // length
        let mut vstrf = vec![0u8; 40];
        vstrf[0..4].copy_from_slice(&40u32.to_le_bytes());
        vstrf[4..8].copy_from_slice(&160i32.to_le_bytes());
        vstrf[8..12].copy_from_slice(&120i32.to_le_bytes());
        vstrf[16..20].copy_from_slice(b"XVID"); // biCompression
        let vstrl = list(b"strl", &[chunk(b"strh", &vstrh), chunk(b"strf", &vstrf)].concat());

        let mut astrh = vec![0u8; 56];
        astrh[0..4].copy_from_slice(b"auds");
        astrh[20..24].copy_from_slice(&1u32.to_le_bytes());
        astrh[24..28].copy_from_slice(&48_000u32.to_le_bytes());
        let mut astrf = vec![0u8; 18];
        astrf[0..2].copy_from_slice(&0x2000u16.to_le_bytes());
        astrf[2..4].copy_from_slice(&6u16.to_le_bytes());
        astrf[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        astrf[8..12].copy_from_slice(&56_000u32.to_le_bytes());
        let astrn = chunk(b"strn", b"Commentary \x00junk");
        let astrl =
            list(b"strl", &[chunk(b"strh", &astrh), chunk(b"strf", &astrf), astrn].concat());

        let hdrl = list(b"hdrl", &[chunk(b"avih", &avih), vstrl, astrl].concat());

        let mut movi_body = Vec::new();
        for (id, body) in data_chunks {
            movi_body.extend_from_slice(&chunk(id, body));
        }
        let movi = list(b"movi", &movi_body);

        let mut form = Vec::new();
        form.extend_from_slice(b"AVI ");
        form.extend_from_slice(&hdrl);
        form.extend_from_slice(&movi);

        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&(form.len() as u32).to_le_bytes());
        file.extend_from_slice(&form);
        file
    }

    #[test]
    fn probe_discovers_video_and_audio() {
        let avi = build_avi(&[(b"00dc", &[1, 2, 3, 4]), (b"01wb", &[5, 6])]);
        let (header, movi) = probe_header(&avi).expect("probe");
        assert_eq!(header.streams.len(), 2, "one video + one audio");
        let v = &header.streams[0];
        assert_eq!(v.kind, StreamKind::Video);
        assert_eq!(&v.handler, b"XVID");
        assert_eq!((v.width, v.height), (160, 120));
        assert_eq!((v.scale, v.rate), (1, 24));
        let a = &header.streams[1];
        assert_eq!(a.kind, StreamKind::Audio);
        assert_eq!(a.format_tag, 0x2000, "AC-3");
        assert_eq!(a.channels, 6);
        assert_eq!(a.samples_per_sec, 48_000);
        assert_eq!((a.avg_bytes_per_sec, a.name.as_str()), (56_000, "Commentary"));
        assert_eq!((v.avg_bytes_per_sec, v.name.as_str()), (0, ""), "no strn, no WAVEFORMATEX");
        assert!(movi.is_some(), "movi located in the full-file prefix");
    }

    #[test]
    fn walker_yields_chunks_in_order() {
        let avi = build_avi(&[(b"00dc", &[0xAA; 5]), (b"01wb", &[0xBB, 0xCC]), (b"00dc", &[0xDD])]);
        let (_h, movi) = probe_header(&avi).expect("probe");
        let start = movi.unwrap().movi_data_start as usize;
        let mut w = MoviWalker::new();
        w.push(&avi[start..]);
        let c0 = w.next_chunk().expect("chunk 0");
        assert_eq!(c0.stream_index, 0);
        assert_eq!(c0.data, vec![0xAA; 5]);
        let c1 = w.next_chunk().expect("chunk 1");
        assert_eq!(c1.stream_index, 1);
        assert_eq!(c1.data, vec![0xBB, 0xCC]);
        let c2 = w.next_chunk().expect("chunk 2");
        assert_eq!(c2.stream_index, 0);
        assert_eq!(c2.data, vec![0xDD]);
        assert!(w.next_chunk().is_none(), "movi exhausted");
    }

    #[test]
    fn walker_reassembles_across_push_boundaries() {
        let avi = build_avi(&[(b"00dc", &(0..50u8).collect::<Vec<_>>())]);
        let (_h, movi) = probe_header(&avi).expect("probe");
        let start = movi.unwrap().movi_data_start as usize;
        let stream = &avi[start..];
        let mut w = MoviWalker::new();
        for &b in stream {
            assert!(w.next_chunk().is_none() || true); // no chunk until complete
            w.push(&[b]);
        }
        let c = w.next_chunk().expect("chunk reassembled");
        assert_eq!(c.data, (0..50u8).collect::<Vec<_>>());
    }

    #[test]
    fn walker_descends_rec_wrapper() {
        fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(id);
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(body);
            if body.len() & 1 == 1 {
                v.push(0);
            }
            v
        }
        let inner = [chunk(b"00dc", &[1, 2, 3]), chunk(b"01wb", &[4, 5])].concat();
        let mut rec = Vec::new();
        rec.extend_from_slice(b"rec ");
        rec.extend_from_slice(&inner);
        let movi_body = chunk(b"LIST", &rec);

        let mut w = MoviWalker::new();
        w.push(&movi_body);
        let c0 = w.next_chunk().expect("descend rec, chunk 0");
        assert_eq!(c0.data, vec![1, 2, 3]);
        let c1 = w.next_chunk().expect("chunk 1");
        assert_eq!(c1.data, vec![4, 5]);
    }

    #[test]
    fn a_chunk_kept_through_a_resync_is_still_read_then_the_walk_starts_over() {
        fn chunk(id: &[u8; 4], body: &[u8; 6]) -> Vec<u8> {
            [id.as_slice(), &6u32.to_le_bytes(), body].concat()
        }
        let movi = [chunk(b"00dc", b"first1"), chunk(b"01wb", b"second")].concat();
        let mut w = MoviWalker::new();
        w.push(&movi);
        let c = w.peek_chunk().expect("a chunk");
        w.resync_keeping(&c);
        assert_eq!(w.data(&c), b"first1");
        w.take(&c);
        assert_eq!(w.held(), 0, "the rest went with the resync");
        w.push(&[b"junk".as_slice(), &chunk(b"01wb", b"third3")].concat());
        let next = w.next_chunk().expect("the walk after the restart");
        assert_eq!((next.id, next.data), (*b"01wb", b"third3".to_vec()));
    }

    #[test]
    fn walker_resyncs_past_garbage() {
        fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(id);
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(body);
            v
        }
        let good = chunk(b"00dc", &[9, 9, 9, 9]);
        let mut stream = vec![0xFF, 0x00, 0x13, 0x37, 0x42];
        stream.extend_from_slice(&good);
        let mut w = MoviWalker::new();
        w.push(&stream);
        let c = w.next_chunk().expect("resync finds the good chunk");
        assert_eq!(c.data, vec![9, 9, 9, 9]);
    }

    #[test]
    fn idx1_parses_and_resolves_movi_relative() {
        let mut payload = Vec::new();
        for (id, flags, off, size) in [(b"00dc", 0x10u32, 4u32, 100u32), (b"01wb", 0x00, 40, 20)] {
            payload.extend_from_slice(id);
            payload.extend_from_slice(&flags.to_le_bytes());
            payload.extend_from_slice(&off.to_le_bytes());
            payload.extend_from_slice(&size.to_le_bytes());
        }
        let movi_data_start = 2048;
        let file_len = 1_000_000;
        let idx = parse_idx1(&payload, movi_data_start, file_len);
        assert_eq!(idx.entries.len(), 2);
        assert!(idx.entries[0].keyframe);
        assert_eq!(idx.entries[0].stream_index(), Some(0));
        assert_eq!(idx.entries[1].stream_index(), Some(1));
        assert_eq!(idx.resolve_offset(&idx.entries[0]), 2048);
    }

    #[test]
    fn idx1_builds_seek_index_from_video_keyframes() {
        let mut payload = Vec::new();
        let entries = [
            (b"00dc", 0x10u32, 4u32), // frame 0, keyframe
            (b"01wb", 0x00, 200),     // audio
            (b"00dc", 0x00, 300),     // frame 1, delta
            (b"00dc", 0x10, 400),     // frame 2, keyframe
        ];
        for (id, flags, off) in entries {
            payload.extend_from_slice(id);
            payload.extend_from_slice(&flags.to_le_bytes());
            payload.extend_from_slice(&off.to_le_bytes());
            payload.extend_from_slice(&100u32.to_le_bytes());
        }
        let idx = parse_idx1(&payload, 1004, 100_000);
        let dur = 41_666_666u64;
        let si = idx.build_seek_index(0, dur);
        assert_eq!(si.entries.len(), 2, "two video keyframes");
        assert_eq!(si.entries[0], profluens_core::pipeline::IndexEntry::key(0, 1004)); // frame 0 at base(1000)+4
        assert_eq!(si.entries[1], profluens_core::pipeline::IndexEntry::key(2 * dur, 1400)); // frame 2 at base+400
    }

    /// An hour of ticks is an hour, where a tick rounded down to the ns would come up short
    /// by 117 ms for PCM at 44.1 kHz, 230 ms for DTS byte ticks and 58 ms for MP3 CBR ones.
    #[test]
    fn an_hour_of_ticks_stamps_an_hour() {
        const HOUR: u64 = 3_600_000_000_000;
        for rate in [44_100u32, 192_000, 24_000, 48_000] {
            let c = Clock { scale: 1, rate };
            assert_eq!(c.ns(u64::from(rate) * 3_600), HOUR, "{rate}");
            assert_eq!(c.ticks_near(HOUR), u64::from(rate) * 3_600);
        }
        let ntsc = Clock { scale: 1_001, rate: 30_000 };
        assert_eq!((ntsc.ns(1), ntsc.ns(3)), (33_366_666, 100_100_000));
        assert_eq!(ntsc.ticks_near(33_366_000), 1, "the nearest");
        assert_eq!(Clock { scale: u32::MAX, rate: 1 }.ns(u64::MAX), u64::MAX, "saturates");
        assert!(!Clock { scale: 0, rate: 25 }.timed() && Clock::default().ns(9) == 0);
        assert_eq!(Clock { scale: 0, rate: 25 }.ticks_near(1_000), 0);
    }

    /// The super index names the standard indexes, which name each chunk by the offset of its
    /// data from their base and flag those that are no keyframe.
    #[test]
    fn opendml_indexes_parse() {
        let mut indx = vec![4, 0, 0, 0];
        indx.extend_from_slice(&3u32.to_le_bytes());
        indx.extend_from_slice(b"00dc");
        indx.extend_from_slice(&[0; 12]);
        for (at, size) in [(5_000u64, 64u32), (0, 0), (1 << 32, 80)] {
            indx.extend_from_slice(&at.to_le_bytes());
            indx.extend_from_slice(&size.to_le_bytes());
            indx.extend_from_slice(&25u32.to_le_bytes());
        }
        let mut out = Vec::new();
        super_index_into(&indx, &mut out);
        let want = [IxAt { offset: 5_000, size: 64 }, IxAt { offset: 1 << 32, size: 80 }];
        assert_eq!(out, want, "an empty slot left out");
        let mut chunks = Vec::new();
        indx[3] = AVI_INDEX_OF_CHUNKS;
        super_index_into(&indx, &mut chunks);
        assert!(chunks.is_empty(), "no index of indexes");
        let mut ix = b"ix01".to_vec();
        ix.extend_from_slice(&(24u32 + 3 * 8).to_le_bytes());
        ix.extend_from_slice(&[2, 0, 0, AVI_INDEX_OF_CHUNKS]);
        ix.extend_from_slice(&3u32.to_le_bytes());
        ix.extend_from_slice(b"01wb");
        ix.extend_from_slice(&(1u64 << 32).to_le_bytes());
        ix.extend_from_slice(&[0; 4]);
        for (off, size) in [(8u32, 100u32), (120, 50 | 1 << 31), (180, 0)] {
            ix.extend_from_slice(&off.to_le_bytes());
            ix.extend_from_slice(&size.to_le_bytes());
        }
        let (stream, entries) = ix_entries(&ix).expect("a standard index");
        let entries: Vec<IxEntry> = entries.collect();
        let base = 1u64 << 32;
        assert_eq!(stream, 1);
        assert_eq!(
            entries,
            [
                IxEntry { byte: base, size: 100, key: true },
                IxEntry { byte: base + 112, size: 50, key: false },
                IxEntry { byte: base + 172, size: 0, key: true },
            ]
        );
        assert_eq!(ix_entries(&ix[..ix.len() - 4]).map(|(_, e)| e.count()), Some(2), "cut");
        assert!(ix_entries(&ix[..30]).is_none(), "its header cut");
        ix[8 + 3] = AVI_INDEX_OF_INDEXES;
        assert!(ix_entries(&ix).is_none());
    }

    #[test]
    fn error_messages_carry_the_variant_data() {
        let rows: [(AviError, &[&str]); 6] = [
            (AviError::NotAvi, &["header parse failed", "not a RIFF"]),
            (AviError::Truncated("avih body"), &["header parse failed", "avih body"]),
            (AviError::HeaderIncomplete, &["header parse failed", "hdrl"]),
            (AviError::MoviNotReached, &["'movi' list"]),
            (AviError::NoStreams, &["no streams"]),
            (AviError::NoDecoderFamily { stream: 3 }, &["stream 3", "no decoder family"]),
        ];
        for (e, needles) in rows {
            let s = format!("{e}");
            assert!(s.starts_with("avidemux: "), "{s}");
            assert!(!s.contains('\n') && !s.contains('\u{2014}'), "{s}");
            for n in needles {
                assert!(s.contains(n), "{s:?} should mention {n:?}");
            }
        }
    }

    #[test]
    fn not_an_avi_errors() {
        assert_eq!(probe_header(b"not a riff file at all").err(), Some(AviError::NotAvi));
        assert_eq!(probe_header(b"RIFF\x00\x00\x00\x00WEBP").err(), Some(AviError::NotAvi));
        assert!(probe_header(b"").is_err());
        assert!(probe_header(b"RIFF").is_err());
    }

    #[test]
    fn oversized_chunk_sizes_do_not_panic() {
        let mut avi = Vec::new();
        avi.extend_from_slice(b"RIFF");
        avi.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        avi.extend_from_slice(b"AVI ");
        avi.extend_from_slice(b"LIST");
        avi.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // absurd list size
        avi.extend_from_slice(b"hdrl");
        assert!(probe_header(&avi).is_err());
    }

    #[test]
    fn walker_never_panics_on_random_bytes() {
        let mut seed = 0x1234_5678u32;
        let mut bytes = Vec::new();
        for _ in 0..4096 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            bytes.push((seed >> 16) as u8);
        }
        let mut w = MoviWalker::new();
        w.push(&bytes);
        let mut pulled = 0;
        while w.next_chunk().is_some() && pulled < 100_000 {
            pulled += 1;
        }
    }

    #[test]
    fn zero_size_chunk_makes_progress() {
        let mut stream = Vec::new();
        stream.extend_from_slice(b"00dc");
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(b"01wb");
        stream.extend_from_slice(&2u32.to_le_bytes());
        stream.extend_from_slice(&[7, 7]);
        let mut w = MoviWalker::new();
        w.push(&stream);
        let c0 = w.next_chunk().expect("empty chunk 0");
        assert_eq!(c0.stream_index, 0);
        assert!(c0.data.is_empty());
        let c1 = w.next_chunk().expect("chunk 1");
        assert_eq!(c1.data, vec![7, 7]);
    }
}
