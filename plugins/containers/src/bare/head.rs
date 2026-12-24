//! What a bare file is, read once at open from its head and its tail, [`OpenAt`] asks the caller
//! for the bytes. A FLAC file's metadata blocks, an MPEG audio file's Xing frame, an ADTS file's
//! first frames, and the trailing ID3v1 and APEv2 tags that the audio ends before.

// Cold, the opener runs once per file.
#![allow(clippy::disallowed_methods)]

use crate::bare::BareError;
use crate::bare::flac::{self, MAX_HEADER, STREAMINFO_LEN, StreamInfo};
use crate::bare::reader::header;
use crate::bare::sync::{self, SyncKind};
use profluens_audio::{SampleFormat, WavError};
use profluens_codec_parsers::mpeg_audio::Header as MpaHeader;
use profluens_core::fetch::{Fetch, Need, Step};
use std::ops::Range;

/// The head read at open, the metadata or the ID3v2 tag and the first frames.
const HEAD: u64 = 128 << 10;
/// Metadata blocks or an ID3v2 tag past this are not read.
const MAX_META: u64 = 64 << 20;
/// The bytes the tail read covers, an ID3v1 tag and an APEv2 footer before it.
const TAIL: u64 = 160;
/// An APEv2 tag past this is not read.
const MAX_APE: u64 = 1 << 20;
/// FLAC metadata blocks read at open, a real file has a handful.
const MAX_BLOCKS: usize = 1024;
/// A FLAC PICTURE block past this is not read, a 16 MiB image and its fields.
const MAX_PICTURE_BLOCK: u64 = (16 << 20) + (64 << 10);
/// Sample frames a PCM unit holds at most, and its bytes at most.
const PCM_FRAMES: u64 = 4096;
const PCM_UNIT: u64 = 64 << 10;
/// ADTS sampling frequencies by index, ISO/IEC 14496-3 1.6.3.4.
const ADTS_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// A bare file by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareKind {
    Flac,
    Mp3,
    Adts,
    Wav,
    Ac3,
    Eac3,
    Dts,
}

/// What frames of the stream must match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Flac {
        si: StreamInfo,
        variable: bool,
    },
    Mpa {
        stream: MpaHeader,
    },
    Adts {
        profile: u8,
        sfi: u8,
        channels: u8,
    },
    /// AC-3, E-AC-3 or DTS, primary frames matching `key`.
    Sync {
        kind: SyncKind,
        key: u32,
        channels: u8,
        depth: u8,
    },
    /// Interleaved PCM, `align` bytes a sample frame, `mask` the WAVE speakers or 0.
    Pcm {
        sample: SampleFormat,
        channels: u16,
        align: u32,
        mask: u32,
    },
}

/// What is kept of a bare file, read once at open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BareHead {
    pub codec: Codec,
    pub family: &'static str,
    /// The codec head a run opens with, empty for MPEG audio.
    pub head: Vec<u8>,
    /// The first audio frame, past tags and the Xing frame.
    pub first: u64,
    /// Audio ends here, trailing tags cut off.
    pub end: u64,
    pub rate: u32,
    /// Samples per frame, 0 for FLAC.
    pub spf: u32,
    /// Samples in the stream, 0 unknown.
    pub samples: u64,
    pub duration_ns: i64,
    /// Seek points, sample and byte, of a SEEKTABLE or a Xing table, ascending.
    pub points: Vec<(u64, u64)>,
    /// Bytes per frame as a fraction when every frame is of one bitrate.
    pub cbr: Option<(u64, u64)>,
    /// LAME encoder delay and padding in samples, the gapless trim, not applied to stamps.
    pub gapless: (u32, u32),
    /// The stream goes on behind the bytes its Xing or Info frame counts, as MP3 files put one
    /// behind the other do. What the frame says of the end is that of the first one.
    pub outlasts_tag: bool,
}

impl BareHead {
    pub fn ns(&self, sample: u64) -> i64 {
        (u128::from(sample) * 1_000_000_000 / u128::from(self.rate.max(1))).min(i64::MAX as u128)
            as i64
    }

    /// Where an MP3's real audio ends in ns on the clock of its stamps less the LAME delay, from
    /// the stream's samples less the delay and the padding, the decoder's 529 samples ahead of
    /// them. 0 without a LAME tag or a sample count and where the stream goes on behind them.
    pub fn audio_end_ns(&self) -> u64 {
        let (delay, padding) = (u64::from(self.gapless.0), u64::from(self.gapless.1));
        match self.codec {
            Codec::Mpa { .. }
                if self.gapless != (0, 0) && self.samples != 0 && !self.outlasts_tag =>
            {
                let real = self.samples.saturating_sub(delay).saturating_sub(padding);
                self.ns(real + crate::mp3::index::DECODER_DELAY).max(0) as u64
            }
            _ => 0,
        }
    }

    /// The sample at `ns`, rounded, so the stamp of a sample gives that sample back.
    pub(crate) fn sample_at(&self, ns: i64) -> u64 {
        ((u128::from(ns.max(0) as u64) * u128::from(self.rate) + 500_000_000) / 1_000_000_000)
            as u64
    }

    pub fn channels(&self) -> u8 {
        match self.codec {
            Codec::Flac { si, .. } => si.channels,
            Codec::Mpa { stream } => stream.channel_count(),
            Codec::Adts { channels, .. } | Codec::Sync { channels, .. } => channels,
            Codec::Pcm { channels, .. } => channels.min(255) as u8,
        }
    }

    /// Bits a sample, 16 for the lossy codecs, the source's where DTS states it.
    pub fn depth(&self) -> u8 {
        match self.codec {
            Codec::Flac { si, .. } => si.bits,
            Codec::Sync { depth, .. } if depth > 0 => depth,
            Codec::Pcm { sample, .. } => sample.bits() as u8,
            Codec::Mpa { .. } | Codec::Adts { .. } | Codec::Sync { .. } => 16,
        }
    }

    /// The speakers a WAVE header states when they are as many as its channels, else 0.
    pub fn layout(&self) -> u64 {
        match self.codec {
            Codec::Pcm { channels, mask, .. } if mask.count_ones() == u32::from(channels) => {
                u64::from(mask)
            }
            _ => 0,
        }
    }

    /// Bits a second, on the line of a CBR stream, else the audio over the duration, 0 unknown.
    pub fn bitrate(&self) -> u32 {
        match (self.cbr, self.duration_ns) {
            (Some((num, den)), _) => {
                (u128::from(num) * u128::from(self.rate) * 8
                    / u128::from(den.max(1))
                    / u128::from(self.spf.max(1))) as u32
            }
            (None, d) if d > 0 => {
                (u128::from(self.end.saturating_sub(self.first)) * 8_000_000_000 / d as u128) as u32
            }
            _ => 0,
        }
    }
}

/// The tag bytes an opener read on the way, for the caller to parse. Spans index `head`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawTags {
    /// The file from byte 0 as far as the opener read it.
    pub head: Vec<u8>,
    /// The ID3v2 tag is `head[..id3v2]`.
    pub id3v2: usize,
    /// A trailing ID3v1 tag, 128 bytes or none.
    pub v1: Vec<u8>,
    /// A trailing APEv2 tag, none past 1 MiB.
    pub ape: Vec<u8>,
    /// FLAC VORBIS_COMMENT block bodies.
    pub comments: Vec<Range<usize>>,
    /// FLAC VORBIS_COMMENT block bodies fetched past `head` when skipping picture blocks.
    pub detached_comments: Vec<Vec<u8>>,
    /// FLAC PICTURE block bodies, an oversized one left out.
    pub pictures: Vec<Range<usize>>,
}

impl RawTags {
    pub fn id3v2(&self) -> &[u8] {
        self.head.get(..self.id3v2).unwrap_or(&[])
    }

    /// The bytes of a span of `head`.
    pub fn span(&self, r: &Range<usize>) -> &[u8] {
        self.head.get(r.clone()).unwrap_or(&[])
    }

    /// Every FLAC VORBIS_COMMENT body in file order, whether inside `head` or fetched past it.
    pub fn comment_blocks(&self) -> impl Iterator<Item = &[u8]> {
        self.comments
            .iter()
            .map(|range| self.span(range))
            .chain(self.detached_comments.iter().map(Vec::as_slice))
    }
}

/// An ADTS header, profile, frequency index, channels, frame length, header length and
/// samples, ISO/IEC 14496-3 1.A.2.2.
pub(crate) fn adts(b: &[u8]) -> Option<(u8, u8, u8, u64, u64, u32)> {
    let b = b.get(..7)?;
    if b[0] != 0xFF || b[1] & 0xF6 != 0xF0 {
        return None;
    }
    let skip = if b[1] & 1 == 1 { 7 } else { 9 };
    let (profile, sfi) = (b[2] >> 6, (b[2] >> 2) & 0xF);
    let ch = ((b[2] & 1) << 2) | (b[3] >> 6);
    let len = (u64::from(b[3] & 3) << 11) | (u64::from(b[4]) << 3) | u64::from(b[5] >> 5);
    let blocks = u32::from(b[6] & 3) + 1;
    (sfi < 13 && len > skip).then_some((profile, sfi, ch, len, skip, blocks * 1024))
}

/// The read in flight of [`OpenAt`], or the step it runs next when it needs none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenState {
    Start,
    /// The file's first [`HEAD`] bytes.
    Head,
    /// FLAC, the bytes through the `fLaC` magic.
    Magic,
    /// FLAC, the header of the `n`th metadata block at `p`.
    Block {
        p: u64,
        n: usize,
    },
    /// FLAC, the body of the block at `p` and the header behind it.
    Body {
        p: u64,
        n: usize,
        last: bool,
        kind: u8,
        size: u64,
    },
    /// MPEG audio and ADTS, the ID3v2 tag and a window of audio behind it.
    Window,
    /// The tail, the audio from `from` on.
    Tail {
        from: u64,
    },
    /// An APEv2 tag that ends `cut` bytes before the end, before an ID3v1 tag of `v1`.
    Ape {
        cut: u64,
        v1: usize,
    },
    /// FLAC, the first frame's header, the audio ending at `end`.
    Frame {
        end: u64,
    },
    /// WAV, the head grown until it holds the `data` chunk's header.
    Wav,
}

/// Opens a bare FLAC, MP3, ADTS, AC-3, E-AC-3 or DTS file of `len` bytes, the head, the trailing
/// tags, and the tag bytes the file holds, or a WAV file's head to its `data` chunk. The head
/// grows a read at a time, the tail is read once.
#[derive(Debug)]
pub struct OpenAt {
    len: u64,
    kind: BareKind,
    state: OpenState,
    tags: RawTags,
    /// The tail read, the ID3v1 tag once the audio's end is known.
    tail: Vec<u8>,
    /// Where the read in flight starts in its buffer.
    from: usize,
    /// The ID3v2 tag's length.
    tag: u64,
    si: Option<StreamInfo>,
    si_bytes: [u8; STREAMINFO_LEN],
    seek: Vec<(u64, u64)>,
    first: u64,
    /// The file's first bytes read already, the head the first run starts from.
    seed: Vec<u8>,
    /// Contiguous file prefix length from byte 0 held in `tags.head`.
    head_len: u64,
    /// Positioned read buffer for FLAC blocks and frame header past `head_len`.
    scratch: Vec<u8>,
    scratch_at: u64,
    /// Whether FLAC PICTURE blocks are read.
    pictures: bool,
}

impl OpenAt {
    pub fn new(len: u64, kind: BareKind) -> Self {
        OpenAt::with_head(len, kind, Vec::new())
    }

    /// Starts from `head`, the file's first bytes read already, and reads only past it. Consumed
    /// by the first run.
    pub fn with_head(len: u64, kind: BareKind, mut head: Vec<u8>) -> Self {
        head.truncate(usize::try_from(len).unwrap_or(usize::MAX));
        OpenAt {
            seed: head,
            len,
            kind,
            state: OpenState::Start,
            tags: RawTags::default(),
            tail: Vec::new(),
            from: 0,
            tag: 0,
            si: None,
            si_bytes: [0; STREAMINFO_LEN],
            seek: Vec::new(),
            first: 0,
            head_len: 0,
            scratch: Vec::new(),
            scratch_at: 0,
            pictures: true,
        }
    }

    /// Whether FLAC PICTURE blocks are read. When false, picture blocks are skipped without I/O.
    pub fn with_pictures(mut self, pictures: bool) -> Self {
        self.pictures = pictures;
        self
    }

    /// Grows the head, the file from byte 0, to `to` bytes in one read, then runs `state`. The
    /// read, None when the head holds them.
    fn extend(&mut self, state: OpenState, to: u64) -> Result<Option<Need>, BareError> {
        self.state = state;
        let (to, have) = (to.min(self.len), self.tags.head.len());
        if to as usize <= have {
            return Ok(None);
        }
        if to > MAX_META {
            return Err(BareError::TooLarge);
        }
        self.tags.head.resize(to as usize, 0);
        self.from = have;
        Ok(Some(Need { at: have as u64, len: to as usize - have }))
    }

    /// Bytes at `[at..at + len)` from the contiguous head prefix or the positioned scratch buffer.
    fn slice(&self, at: u64, len: u64) -> Option<&[u8]> {
        let end = at.checked_add(len)?;
        if end <= self.head_len {
            return self.tags.head.get(at as usize..end as usize);
        }
        let rel = at.checked_sub(self.scratch_at)?;
        let rel_end = rel.checked_add(len)?;
        self.scratch.get(rel as usize..rel_end as usize)
    }

    /// Ensures `[at..at + want)` is available in the head prefix or positioned scratch buffer,
    /// fetching up to `fetch` bytes when a read is needed.
    fn ensure_flac(
        &mut self,
        state: OpenState,
        at: u64,
        want: u64,
        fetch: u64,
    ) -> Result<Option<Need>, BareError> {
        self.state = state;
        if want == 0 || self.slice(at, want).is_some() {
            return Ok(None);
        }
        let avail = self.len.saturating_sub(at);
        let read_len = fetch.max(want).min(avail);
        if read_len == 0 {
            return Ok(None);
        }
        if read_len > MAX_META {
            return Err(BareError::TooLarge);
        }
        self.scratch_at = at;
        self.scratch.clear();
        self.scratch.resize(read_len as usize, 0);
        self.from = 0;
        Ok(Some(Need { at, len: read_len as usize }))
    }

    /// The metadata block at `p`, the `n`th.
    fn block(&mut self, p: u64, n: usize) -> Result<Option<Need>, BareError> {
        if n == MAX_BLOCKS {
            return Err(BareError::Malformed(p));
        }
        if self.pictures {
            self.extend(OpenState::Block { p, n }, p + 4)
        } else {
            self.ensure_flac(OpenState::Block { p, n }, p, 4, 4)
        }
    }

    /// The block at `p` handled, the next one or the audio behind the last.
    fn after_block(
        &mut self,
        p: u64,
        n: usize,
        last: bool,
        size: u64,
    ) -> Result<Option<Need>, BareError> {
        let next = p.saturating_add(4).saturating_add(size);
        if !(last || next >= self.len) {
            return self.block(next, n + 1);
        }
        if self.si.is_none() {
            return Err(BareError::BadHead("flac"));
        }
        self.first = next;
        Ok(self.tail(next))
    }

    /// Whether the block at `p` is the last, its type and its size.
    fn block_head(&self, p: u64) -> Result<(bool, u8, u64), BareError> {
        let Some(b) = self.slice(p, 4) else {
            return Err(BareError::Malformed(p));
        };
        Ok((b[0] & 0x80 != 0, b[0] & 0x7F, u64::from(u32::from_be_bytes([0, b[1], b[2], b[3]]))))
    }

    /// The trailing ID3v1 and APEv2 tags of the audio from `from` on, in the tail read.
    fn tail(&mut self, from: u64) -> Option<Need> {
        let from = from.min(self.len);
        let at = self.len.saturating_sub(TAIL).max(from);
        self.state = OpenState::Tail { from };
        self.tail.clear();
        self.tail.resize((self.len - at) as usize, 0);
        self.from = 0;
        // a head that holds the whole file holds the tail too
        let prefix = &self.tags.head[..self.head_len.min(self.tags.head.len() as u64) as usize];
        if let Some(b) = prefix.get(at as usize..).filter(|b| b.len() == self.tail.len()) {
            self.tail.copy_from_slice(b);
            return None;
        }
        (at < self.len).then_some(Need { at, len: (self.len - at) as usize })
    }

    /// The trailing tags read, the audio ends `cut` bytes before the file does.
    fn after_tail(&mut self, cut: u64, v1: usize) -> Result<Step<(BareHead, RawTags)>, BareError> {
        let (len, tag) = (self.len, self.tag);
        self.tail.drain(..self.tail.len() - v1);
        self.tags.v1 = std::mem::take(&mut self.tail);
        let end = len - cut;
        let h = match self.kind {
            BareKind::Flac => {
                let need = if self.pictures {
                    self.extend(OpenState::Frame { end }, self.first + MAX_HEADER as u64)?
                } else {
                    let avail = self.len.saturating_sub(self.first).min(MAX_HEADER as u64);
                    self.ensure_flac(OpenState::Frame { end }, self.first, avail, avail)?
                };
                if let Some(need) = need {
                    return Ok(Step::Need(need));
                }
                return self.flac(end);
            }
            BareKind::Adts => {
                open_adts(self.tags.head.get(tag as usize..).unwrap_or(&[]), tag, end)?
            }
            BareKind::Mp3 => open_mp3(self.tags.head.get(tag as usize..).unwrap_or(&[]), tag, end)?,
            BareKind::Ac3 | BareKind::Eac3 | BareKind::Dts => {
                let kind = match self.kind {
                    BareKind::Ac3 => SyncKind::Ac3,
                    BareKind::Eac3 => SyncKind::Eac3,
                    _ => SyncKind::Dts,
                };
                open_sync(kind, self.tags.head.get(tag as usize..).unwrap_or(&[]), tag, end)?
            }
            BareKind::Wav => return Err(BareError::NoStreams),
        };
        self.state = OpenState::Start;
        Ok(Step::Done((h, std::mem::take(&mut self.tags))))
    }

    /// The FLAC head once the first frame's header is read.
    fn flac(&mut self, end: u64) -> Result<Step<(BareHead, RawTags)>, BareError> {
        let (first, si) = (self.first, self.si.unwrap_or_default());
        let avail = self.len.saturating_sub(first).min(MAX_HEADER as u64);
        let frame_bytes = if let Some(bytes) = self.slice(first, avail) {
            Some(bytes)
        } else if first >= self.scratch_at && !self.scratch.is_empty() {
            self.scratch.get((first - self.scratch_at) as usize..)
        } else if first < self.head_len {
            self.tags.head.get(first as usize..self.head_len as usize)
        } else {
            None
        };
        let f = frame_bytes
            .and_then(|bytes| flac::frame(bytes, &si))
            .ok_or(BareError::Malformed(first))?;
        let h = BareHead {
            codec: Codec::Flac { si, variable: f.variable },
            family: "flac",
            head: flac::codec_head(&self.si_bytes),
            first,
            end,
            rate: si.rate,
            spf: 0,
            samples: si.total,
            duration_ns: 0,
            points: self
                .seek
                .iter()
                .filter_map(|&(s, o)| Some((s, first.checked_add(o)?)))
                .filter(|p| p.1 < end)
                .collect(),
            cbr: None,
            gapless: (0, 0),
            outlasts_tag: false,
        };
        let duration_ns = h.ns(si.total);
        self.state = OpenState::Start;
        Ok(Step::Done((BareHead { duration_ns, ..h }, std::mem::take(&mut self.tags))))
    }

    /// The PCM of a WAV head, its tags left alone, the head grown while the `data` chunk lies
    /// past it.
    fn wav(&mut self) -> Result<Step<(BareHead, RawTags)>, BareError> {
        let have = self.tags.head.len() as u64;
        let h = match profluens_audio::parse_wav_header(&self.tags.head) {
            Ok(h) => h,
            Err(WavError::NeedMore) if have < self.len => {
                return match self.extend(OpenState::Wav, have.saturating_mul(2).max(HEAD))? {
                    Some(need) => Ok(Step::Need(need)),
                    None => Err(BareError::Malformed(have)),
                };
            }
            Err(WavError::NeedMore | WavError::Malformed) => {
                return Err(BareError::Malformed(have));
            }
            Err(WavError::NotRiff | WavError::NotWave) => return Err(BareError::NoStreams),
            Err(WavError::BadFmt | WavError::NoFmt) => return Err(BareError::BadHead("wav")),
            Err(WavError::Unsupported { .. }) => return Err(BareError::Unsupported("wav format")),
        };
        let f = h.format;
        let align = f.frame_stride() as u64;
        let first = h.data_offset as u64;
        if align == 0 || first > self.len || align > PCM_UNIT {
            return Err(BareError::Malformed(first));
        }
        let held = self.len - first;
        let data = h.data_len.map_or(held, |d| d.min(held));
        let samples = data / align;
        let spf = (PCM_UNIT / align).min(PCM_FRAMES);
        let codec = Codec::Pcm {
            sample: f.format,
            channels: f.channels,
            align: align as u32,
            mask: wav_mask(&self.tags.head),
        };
        let h = BareHead {
            codec,
            family: profluens_audio::FAMILY,
            head: Vec::new(),
            first,
            end: first + samples * align,
            rate: f.sample_rate,
            spf: spf as u32,
            samples,
            duration_ns: 0,
            points: Vec::new(),
            cbr: Some((spf * align, 1)),
            gapless: (0, 0),
            outlasts_tag: false,
        };
        self.state = OpenState::Start;
        let duration_ns = h.ns(samples);
        Ok(Step::Done((BareHead { duration_ns, ..h }, std::mem::take(&mut self.tags))))
    }

    /// Decides whether to fetch or skip a FLAC metadata block after reading its 4-byte header.
    fn flac_block(&mut self, p: u64, n: usize) -> Result<Option<Need>, BareError> {
        let (last, kind, size) = self.block_head(p)?;
        let body = p + 4;
        let want_body = match kind {
            0 | 3 | 4 => true,
            6 => self.pictures && size <= MAX_PICTURE_BLOCK,
            _ => false,
        };
        if !want_body {
            return self.after_block(p, n, last, size);
        }
        let next_state = OpenState::Body { p, n, last, kind, size };
        if self.pictures {
            return self.extend(next_state, body.saturating_add(size).saturating_add(4));
        }
        let detached_bytes: u64 =
            self.tags.detached_comments.iter().map(|block| block.len() as u64).sum();
        let in_head = body.checked_add(size).is_some_and(|end| end <= self.head_len);
        if !in_head && self.head_len.saturating_add(detached_bytes).saturating_add(size) > MAX_META
        {
            return Err(BareError::TooLarge);
        }
        let fetch = if last { size } else { size.saturating_add(4) };
        self.ensure_flac(next_state, body, size, fetch)
    }

    /// Parses a fetched FLAC metadata block body and advances to the next block.
    fn flac_body(
        &mut self,
        p: u64,
        n: usize,
        last: bool,
        kind: u8,
        size: u64,
    ) -> Result<Option<Need>, BareError> {
        let body = p + 4;
        let in_head = body.checked_add(size).is_some_and(|end| end <= self.head_len);
        match kind {
            0 => {
                let Some(data) = self.slice(body, size) else {
                    return Err(BareError::Malformed(body));
                };
                if let Some(si_slice) = data.get(..STREAMINFO_LEN) {
                    let mut raw_si = [0u8; STREAMINFO_LEN];
                    raw_si.copy_from_slice(si_slice);
                    self.si_bytes = raw_si;
                    self.si = flac::stream_info(&raw_si);
                }
            }
            3 => {
                let Some(data) = self.slice(body, size) else {
                    return Err(BareError::Malformed(body));
                };
                self.seek = flac::seek_points(data);
            }
            4 | 6 => {
                if in_head {
                    let span = body as usize..(body + size) as usize;
                    if kind == 4 {
                        self.tags.comments.push(span);
                    } else {
                        self.tags.pictures.push(span);
                    }
                } else if kind == 4 {
                    let Some(rel) = body.checked_sub(self.scratch_at) else {
                        return Err(BareError::Malformed(body));
                    };
                    let Some(end) = rel.checked_add(size) else {
                        return Err(BareError::Malformed(body));
                    };
                    let Some(data) = self.scratch.get(rel as usize..end as usize) else {
                        return Err(BareError::Malformed(body));
                    };
                    self.tags.detached_comments.push(data.to_vec());
                } else {
                    return Err(BareError::Malformed(body));
                }
            }
            _ => {}
        }
        self.after_block(p, n, last, size)
    }

    fn step(&mut self) -> Result<Step<(BareHead, RawTags)>, BareError> {
        loop {
            let need = match self.state {
                OpenState::Start => {
                    (self.tags, self.si, self.seek) = (RawTags::default(), None, Vec::new());
                    self.tags.head = std::mem::take(&mut self.seed);
                    self.head_len = self.tags.head.len() as u64;
                    self.scratch.clear();
                    self.scratch_at = 0;
                    self.extend(OpenState::Head, HEAD)?
                }
                OpenState::Head | OpenState::Wav if self.kind == BareKind::Wav => {
                    return self.wav();
                }
                OpenState::Wav => return Err(BareError::NoStreams),
                OpenState::Head => {
                    self.tag =
                        crate::mp3::id3::v2_total_len(&self.tags.head).map_or(0, |n| n as u64);
                    match self.kind {
                        BareKind::Flac => self.extend(OpenState::Magic, self.tag + 8)?,
                        // the whole ID3v2 tag for its text and pictures, and 8 KiB of audio
                        // behind it
                        _ => self.extend(
                            OpenState::Window,
                            self.tag + crate::mp3::index::WINDOW as u64,
                        )?,
                    }
                }
                OpenState::Magic => {
                    let tag = self.tag as usize;
                    if self.tags.head.get(tag..tag + 4) != Some(b"fLaC") {
                        return Err(BareError::NoStreams);
                    }
                    self.tags.id3v2 = tag;
                    self.block(self.tag + 4, 0)?
                }
                OpenState::Block { p, n } => self.flac_block(p, n)?,
                OpenState::Body { p, n, last, kind, size } => {
                    self.flac_body(p, n, last, kind, size)?
                }
                OpenState::Window => {
                    // a tag that claims more than the file holds ends with it
                    self.tag = self.tag.min(self.tags.head.len() as u64);
                    self.tags.id3v2 = self.tag as usize;
                    self.tail(self.tag)
                }
                OpenState::Tail { from } => {
                    let (len, tail) = (self.len, &self.tail);
                    let v1 = if tail.len() >= 128 && tail[tail.len() - 128..].starts_with(b"TAG") {
                        128
                    } else {
                        0
                    };
                    let before = &tail[..tail.len() - v1];
                    let ape = crate::mp3::id3::ape_tail_len(before)
                        .map_or(0, |n| n as u64)
                        .min(len - from - (v1 as u64).min(len - from));
                    let cut = v1 as u64 + ape;
                    if ape == 0 || ape > MAX_APE {
                        return self.after_tail(cut, v1);
                    }
                    self.state = OpenState::Ape { cut, v1 };
                    self.tags.ape.clear();
                    self.tags.ape.resize(ape as usize, 0);
                    self.from = 0;
                    Some(Need { at: len - cut, len: ape as usize })
                }
                OpenState::Ape { cut, v1 } => return self.after_tail(cut, v1),
                OpenState::Frame { end } => return self.flac(end),
            };
            if let Some(need) = need {
                return Ok(Step::Need(need));
            }
        }
    }
}

impl Fetch for OpenAt {
    type Out = (BareHead, RawTags);
    type Err = BareError;

    fn poll(&mut self) -> Result<Step<(BareHead, RawTags)>, BareError> {
        let step = self.step();
        if step.is_err() {
            self.state = OpenState::Start;
        }
        step
    }

    fn buf(&mut self) -> &mut [u8] {
        let uses_scratch = !self.pictures
            && matches!(
                self.state,
                OpenState::Block { .. } | OpenState::Body { .. } | OpenState::Frame { .. }
            );
        let b = match self.state {
            OpenState::Tail { .. } => &mut self.tail,
            OpenState::Ape { .. } => &mut self.tags.ape,
            _ if uses_scratch => &mut self.scratch,
            _ => &mut self.tags.head,
        };
        let from = self.from.min(b.len());
        &mut b[from..]
    }

    fn filled(&mut self, n: usize) {
        let uses_scratch = !self.pictures
            && matches!(
                self.state,
                OpenState::Block { .. } | OpenState::Body { .. } | OpenState::Frame { .. }
            );
        let is_head =
            !uses_scratch && !matches!(self.state, OpenState::Tail { .. } | OpenState::Ape { .. });
        let b = match self.state {
            OpenState::Tail { .. } => &mut self.tail,
            OpenState::Ape { .. } => &mut self.tags.ape,
            _ if uses_scratch => &mut self.scratch,
            _ => &mut self.tags.head,
        };
        let from = self.from.min(b.len());
        b.truncate(from + n.min(b.len() - from));
        if is_head {
            self.head_len = self.tags.head.len() as u64;
        }
    }
}

fn open_mp3(audio: &[u8], tag: u64, end: u64) -> Result<BareHead, BareError> {
    let (_, layout) = crate::mp3::index::head_of(audio, tag, Some(end));
    let mut l = layout.ok_or(BareError::NoStreams)?;
    l.cbr = l.cbr.filter(|&(num, den)| num > 0 && den > 0);
    // a Xing frame that runs past the audio leaves none
    if l.audio > end {
        return Err(BareError::Malformed(l.first));
    }
    let props = crate::mp3::probe_props(audio, end - tag).ok_or(BareError::NoStreams)?;
    if l.stream.frame_len().is_none() {
        return Err(BareError::Unsupported("mp3 free format"));
    }
    let spf = u64::from(l.spf);
    let span = end.saturating_sub(l.audio);
    let frames = match (props.frames, l.cbr) {
        (Some(f), _) => u64::from(f),
        (None, Some((num, den))) => (u128::from(span) * u128::from(den) / u128::from(num)) as u64,
        (None, None) => 0,
    };
    let samples = frames * spf;
    let duration_ns = match (samples, props.duration_ns) {
        (0, Some(d)) => d.min(i64::MAX as u64) as i64,
        (s, _) => {
            (u128::from(s) * 1_000_000_000 / u128::from(l.rate.max(1))).min(i64::MAX as u128) as i64
        }
    };
    let bytes = props
        .stream_bytes
        .map_or(end.saturating_sub(l.first), u64::from)
        .min(end.saturating_sub(l.first));
    let mut points = Vec::new();
    if let (Some(toc), true) = (props.toc, frames > 0 && l.cbr.is_none()) {
        for i in 0..crate::mp3::XingToc::LEN {
            let s = (i as u64 * frames / 100) * spf;
            let b = l.first.saturating_add(toc.byte_at(i, bytes).unwrap_or(0));
            if points.last().is_none_or(|p: &(u64, u64)| s > p.0 && b > p.1) && b < end {
                points.push((s, b));
            }
        }
    }
    // the LAME delay and padding of the Xing or Info frame, as ffmpeg reads them
    let gapless = match (l.header, props.delay, props.padding) {
        (true, Some(d), Some(p)) => (d, p),
        _ => (0, 0),
    };
    // some writers leave the tag's own frame out of the count
    let outlasts_tag = props
        .stream_bytes
        .is_some_and(|bytes| span > u64::from(bytes) + crate::mp3::index::FRAME_MAX);
    Ok(BareHead {
        codec: Codec::Mpa { stream: l.stream },
        family: "mp3",
        head: Vec::new(),
        first: l.audio,
        end,
        rate: l.rate,
        spf: l.spf,
        samples,
        duration_ns,
        points,
        cbr: l.cbr,
        gapless,
        outlasts_tag,
    })
}

fn open_adts(audio: &[u8], tag: u64, end: u64) -> Result<BareHead, BareError> {
    let at = audio
        .windows(2)
        .position(|w| w[0] == 0xFF && w[1] & 0xF6 == 0xF0)
        .ok_or(BareError::NoStreams)?;
    let (profile, sfi, channels, _, _, _) = adts(&audio[at..]).ok_or(BareError::NoStreams)?;
    if channels == 0 {
        return Err(BareError::Unsupported("aac with a PCE"));
    }
    let codec = Codec::Adts { profile, sfi, channels };
    let rate = ADTS_RATES[usize::from(sfi)];
    // the frames the head holds give the average size
    let (mut p, mut n, mut bytes) = (at, 0u64, 0u64);
    while let Some(hd) = audio.get(p..).and_then(|b| header(&codec, b)) {
        if p as u64 + hd.len > audio.len() as u64 {
            break;
        }
        (p, n, bytes) = (p + hd.len as usize, n + 1, bytes + hd.len);
    }
    if n == 0 {
        return Err(BareError::NoStreams);
    }
    let first = tag + at as u64;
    let frames = u128::from(end.saturating_sub(first)) * u128::from(n) / u128::from(bytes);
    let samples = (frames * 1024) as u64;
    let aot = profile + 1;
    let asc = vec![(aot << 3) | (sfi >> 1), ((sfi & 1) << 7) | (channels << 3)];
    let h = BareHead {
        codec,
        family: "aac",
        head: asc,
        first,
        end,
        rate,
        spf: 1024,
        samples,
        duration_ns: 0,
        points: Vec::new(),
        cbr: None,
        gapless: (0, 0),
        outlasts_tag: false,
    };
    Ok(BareHead { duration_ns: h.ns(samples), ..h })
}

/// The WAVE_FORMAT_EXTENSIBLE `dwChannelMask` of the `fmt ` chunk in `head`, 0 without one.
fn wav_mask(head: &[u8]) -> u32 {
    let le = |at: usize| head.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut at = 12usize;
    while let (Some(id), Some(size)) = (head.get(at..at + 4), le(at + 4)) {
        if id == b"fmt " {
            let tag = head.get(at + 8..at + 10).map(|b| u16::from_le_bytes([b[0], b[1]]));
            return match (tag, size >= 24) {
                (Some(0xFFFE), true) => le(at + 28).unwrap_or(0),
                _ => 0,
            };
        }
        at = at.saturating_add(8).saturating_add(size as usize + (size & 1) as usize);
    }
    0
}

/// The first primary frame of `kind` a successor confirms, the frames the head holds giving the
/// average size, the line when every primary frame has one size or bit rate and nothing is
/// attached.
fn open_sync(kind: SyncKind, audio: &[u8], tag: u64, end: u64) -> Result<BareHead, BareError> {
    let audio = &audio[..audio.len().min(end.saturating_sub(tag) as usize)];
    let primary = |at: usize| sync::frame(kind, audio.get(at..)?).filter(|f| !f.attached);
    let confirmed = |at: usize| {
        let f = primary(at)?;
        let next = at + f.len as usize;
        (next >= audio.len() || sync::frame(kind, &audio[next..]).is_some()).then_some(f)
    };
    let (at, f) = (0..audio.len().saturating_sub(1))
        .filter(|&i| sync::is_sync(kind, audio[i], audio[i + 1]))
        .find_map(|i| Some((i, confirmed(i)?)))
        .ok_or(BareError::NoStreams)?;
    let (mut p, mut n, mut bytes, mut same, mut attached) = (at, 0u64, 0u64, true, false);
    while let Some(g) = audio.get(p..).and_then(|b| sync::frame(kind, b)) {
        if p + g.len as usize > audio.len() || (!g.attached && g.key != f.key) {
            break;
        }
        match g.attached {
            true => attached = true,
            false => {
                n += 1;
                same &= if kind == SyncKind::Ac3 { g.kbps == f.kbps } else { g.len == f.len };
            }
        }
        (p, bytes) = (p + g.len as usize, bytes + u64::from(g.len));
    }
    if n == 0 {
        (n, bytes) = (1, u64::from(f.len));
    }
    let cbr = match (kind, same && !attached) {
        (_, false) => None,
        (SyncKind::Ac3, true) => {
            Some((u64::from(f.kbps) * 1000 * u64::from(f.samples), u64::from(f.rate) * 8))
        }
        (_, true) => Some((u64::from(f.len), 1)),
    };
    let first = tag + at as u64;
    let span = u128::from(end.saturating_sub(first));
    let frames = match cbr {
        // a padded line ends a fraction of a frame either side of its whole frames
        Some((num, den)) => (span * u128::from(den) + u128::from(num) / 2) / u128::from(num.max(1)),
        None => span * u128::from(n) / u128::from(bytes.max(1)),
    };
    let samples = u64::try_from(frames * u128::from(f.samples)).unwrap_or(u64::MAX);
    let codec = Codec::Sync { kind, key: f.key, channels: f.channels, depth: f.depth };
    let h = BareHead {
        codec,
        family: kind.family(),
        head: Vec::new(),
        first,
        end,
        rate: f.rate,
        spf: f.samples,
        samples,
        duration_ns: 0,
        points: Vec::new(),
        cbr,
        gapless: (0, 0),
        outlasts_tag: false,
    };
    Ok(BareHead { duration_ns: h.ns(samples), ..h })
}
