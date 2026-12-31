use std::ops::Range;

use profluens_containers::ogg::{
    CAPTURE_PATTERN, GRANULE_NONE, GranuleClock, Mapping, OggReader, PageError, PageHeader,
    VorbisBlocks, flac_frame_samples, granule_clock, opus_packet_samples, parse_comment_body,
    parse_flac_ident, parse_opus_head, parse_speex_head, parse_theora_ident, parse_vorbis_ident,
    speex_packet_samples, stream_duration_ns,
};
use profluens_core::event::TagSink;
use profluens_core::scratch::Arena;

use crate::mp4::OPUS_PREROLL_NS;
use crate::{Desc, OpenError, SkipWhy, Span, TrackDesc, TrackKind, layout};

/// Opus decodes at 48 kHz whatever the input was (RFC 7845 section 5.1).
const OPUS_RATE: u32 = 48_000;

/// Logical streams of the first link taken as tracks, a later bos page is left out.
const MAX_STREAMS: usize = 256;

/// The bytes of tail pages failing their CRC the duration scan checks before it gives up, as
/// `profluens_containers::ogg::last_granule` does.
const TAIL_CRC_MAX: usize = 4 << 20;

/// A logical stream of the first link as its header packets state it.
#[derive(Debug)]
struct Stream {
    serial: u32,
    mapping: Mapping,
    /// The identification packet.
    ident: Span,
    /// Header packets the mapping opens with, the identification packet among them.
    headers: u32,
    /// The comment and setup packets of a Vorbis or Theora stream, its head laces all three.
    rest: [Span; 2],
    packets: u32,
    language: Span,
    title: Span,
    /// The Vorbis comment body, kept for the tags.
    comment: Option<Span>,
    /// The speakers a FLAC stream's comment states.
    layout: Option<u64>,
    /// The most the data packets of its first page last in ticks of its granules.
    lasts: u64,
    /// What it plays starts here or later by that page's granule, `None` while it is not read.
    begins: Option<u64>,
    /// Its last page in the tail that ends a packet, empty when none.
    last: Range<usize>,
    eos: bool,
}

impl Stream {
    /// Takes a data packet, the last that ends on a page of `granule` or one ahead of it.
    fn begin(&mut self, ident: &[u8], data: &[u8], granule: Option<u64>) {
        if self.begins.is_some() {
            return;
        }
        let most = match self.mapping {
            Mapping::Opus => opus_packet_samples(data),
            Mapping::Flac => flac_frame_samples(data),
            Mapping::Speex => speex_packet_samples(ident),
            Mapping::Vorbis => VorbisBlocks::of_ident(ident).map(|blocks| blocks.packet_max()),
            Mapping::Theora => Some(1),
            Mapping::Skeleton | Mapping::Unknown => None,
        };
        self.lasts = self.lasts.saturating_add(most.map_or(u64::MAX, u64::from));
        let Some((granule, clock)) = granule.zip(granule_clock(ident)) else { return };
        let ends = clock.ns(granule).unwrap_or(0);
        let span = match clock {
            // its granule is no plain count
            GranuleClock::Theora(id) => {
                self.lasts.saturating_mul(1_000_000_000 * u64::from(id.fps_den))
                    / u64::from(id.fps_num)
            }
            GranuleClock::Opus { .. } => clock.stamp(self.lasts).unwrap_or(u64::MAX),
            GranuleClock::Rate(_) => clock.ns(self.lasts).unwrap_or(u64::MAX),
        };
        self.begins = Some(ends.saturating_sub(span));
    }
}

/// The LANGUAGE and TITLE comments into the arena.
struct Names<'a> {
    d: &'a mut Desc,
    language: &'a mut Span,
    title: &'a mut Span,
}

impl TagSink for Names<'_> {
    fn text(&mut self, key: &str, value: &str) {
        let slot = match key {
            "LANGUAGE" => &mut *self.language,
            "TITLE" => &mut *self.title,
            _ => return,
        };
        if slot.is_empty() {
            *slot = self.d.put(value.as_bytes());
        }
    }

    fn picture(&mut self, _mime: &str, _data: &[u8]) {}
}

/// The kind, the channels, the rate and the timing of a stream by its identification packet,
/// false for one that does not parse.
fn form(mapping: Mapping, ident: &[u8], t: &mut TrackDesc) -> bool {
    match mapping {
        Mapping::Opus => {
            let Some(h) = parse_opus_head(ident) else { return false };
            (t.channels, t.rate) = (u16::from(h.channels), OPUS_RATE);
            t.delay_ns = u64::from(h.pre_skip) * 1_000_000_000 / u64::from(OPUS_RATE);
            t.seek_preroll_ns = OPUS_PREROLL_NS;
        }
        Mapping::Vorbis => {
            let Some(h) = parse_vorbis_ident(ident) else { return false };
            (t.channels, t.rate) = (u16::from(h.channels), h.sample_rate);
        }
        Mapping::Speex => {
            let Some(h) = parse_speex_head(ident) else { return false };
            (t.channels, t.rate) = (u16::from(h.channels), h.sample_rate);
        }
        Mapping::Flac => {
            let Some(info) = parse_flac_ident(ident) else { return false };
            (t.channels, t.rate, t.depth) = (u16::from(info.channels), info.rate, info.bits);
        }
        Mapping::Theora => {
            let Some(h) = parse_theora_ident(ident) else { return false };
            t.kind = TrackKind::Video;
            (t.width, t.height) = (h.width, h.height);
            t.frame_ns = 1_000_000_000 * u64::from(h.fps_den) / u64::from(h.fps_num);
        }
        Mapping::Skeleton | Mapping::Unknown => t.kind = TrackKind::Other,
    }
    true
}

/// Mappings of three header packets, laced into one head as Matroska's CodecPrivate.
fn xiph(m: Mapping) -> bool {
    matches!(m, Mapping::Vorbis | Mapping::Theora)
}

/// The three header packets Xiph laced as a Matroska CodecPrivate, a 2, the first two lengths
/// in runs of 255, then the packets. The identification packet alone when a later one is
/// missing.
fn laced(d: &mut Desc, p: [Span; 3]) -> Span {
    if p.iter().any(|s| s.is_empty()) {
        return p[0];
    }
    let at = d.arena.len();
    d.arena.push(2);
    for s in &p[..2] {
        let mut n = s.len;
        while n >= 255 {
            d.arena.push(255);
            n -= 255;
        }
        d.arena.push(n as u8);
    }
    for s in p {
        d.arena.extend_from_within(s.range());
    }
    Span { at: at as u32, len: (d.arena.len() - at) as u32 }
}

/// The bos pages of a file and the comment packets behind them, read as the head grows. Every bos
/// page of the first link comes before its data pages (RFC 3533 section 4), a bos page after a
/// data packet starts a chained link and ends the scan.
#[derive(Default)]
pub(crate) struct Scan {
    reader: OggReader,
    streams: Vec<Stream>,
    grouped: bool,
    chained: bool,
    scratch: Arena,
}

impl Scan {
    pub fn new() -> Scan {
        Scan { grouped: true, ..Scan::default() }
    }

    /// Reads the packets `bytes` complete, the next bytes of the file, each comment body kept
    /// when `keep`.
    pub fn push(&mut self, bytes: &[u8], d: &mut Desc, keep: bool) {
        if self.chained {
            return;
        }
        self.reader.push(bytes);
        while let Some(p) = self.reader.next_packet() {
            if p.bos {
                if !self.grouped {
                    self.chained = true;
                    self.reader.recycle(p.data);
                    return;
                }
                let held = self.streams.iter().any(|stream| stream.serial == p.serial);
                if held || self.streams.len() == MAX_STREAMS {
                    self.reader.recycle(p.data);
                    continue;
                }
                let empty = Span::default();
                let mapping = Mapping::identify(&p.data);
                self.streams.push(Stream {
                    serial: p.serial,
                    mapping,
                    ident: d.put(&p.data),
                    headers: mapping.header_packets(&p.data),
                    rest: [empty; 2],
                    packets: 1,
                    language: empty,
                    title: empty,
                    comment: None,
                    layout: None,
                    lasts: 0,
                    begins: None,
                    last: 0..0,
                    eos: false,
                });
                self.reader.recycle(p.data);
                continue;
            }
            if let Some(s) = self.streams.iter_mut().find(|s| s.serial == p.serial) {
                s.packets += 1;
                // a data packet, a bos page after it starts a chained link
                self.grouped &= s.packets <= s.headers;
                if s.packets > s.headers {
                    let ends = (p.last && p.granule != GRANULE_NONE).then_some(p.granule);
                    s.begin(d.arena.get(s.ident.range()).unwrap_or_default(), &p.data, ends);
                }
                if xiph(s.mapping) && (2..=3).contains(&s.packets) {
                    s.rest[s.packets as usize - 2] = d.put(&p.data);
                }
                if s.packets == 2
                    && let Some(body) = s.mapping.comment_body(&p.data)
                {
                    let mut names =
                        Names { d: &mut *d, language: &mut s.language, title: &mut s.title };
                    parse_comment_body(body, &self.scratch, &mut names);
                    if s.mapping == Mapping::Flac {
                        let ident = d.arena.get(s.ident.range()).unwrap_or_default();
                        s.layout = parse_flac_ident(ident)
                            .and_then(|info| layout::of_comment(body, u32::from(info.channels)));
                    }
                    if keep {
                        s.comment = Some(d.put(body));
                    }
                }
            }
            self.reader.recycle(p.data);
        }
    }

    /// The first stream's comment packet is not read yet and may follow.
    pub fn wants_comment(&self) -> bool {
        let commented = |m| {
            matches!(
                m,
                Mapping::Opus | Mapping::Vorbis | Mapping::Theora | Mapping::Speex | Mapping::Flac
            )
        };
        let first = self.streams.first();
        !self.chained && first.is_some_and(|s| s.packets < 2 && commented(s.mapping))
    }

    /// The comment of a FLAC stream of more than two channels, which may state its speakers, is not
    /// read yet. One of fewer has the default ones, its cover art is not read past for that.
    pub fn wants_layout(&self, d: &Desc) -> bool {
        let several = |s: &Stream| {
            let ident = d.arena.get(s.ident.range()).unwrap_or_default();
            parse_flac_ident(ident).is_some_and(|info| info.channels > 2)
        };
        let due = |s: &Stream| s.mapping == Mapping::Flac && s.packets < 2 && several(s);
        !self.chained && self.streams.iter().any(due)
    }

    /// A Vorbis or Theora stream of the first link lacks a header packet yet, its head needs
    /// all three.
    pub fn wants_heads(&self) -> bool {
        !self.chained && self.streams.iter().any(|s| xiph(s.mapping) && s.packets < 3)
    }

    /// When the first sound or picture is shown at the soonest, 0 where a stream's first page is
    /// not read.
    pub fn begins_ns(&self) -> u64 {
        let shown = |s: &&Stream| !matches!(s.mapping, Mapping::Skeleton | Mapping::Unknown);
        self.streams.iter().filter(shown).map(|s| s.begins.unwrap_or(0)).min().unwrap_or(0)
    }

    /// The tracks, the longest stream's duration by the last granule in `tail`, the file's last
    /// bytes, and the comment of the first stream that has one.
    pub fn finish(
        mut self,
        tail: &[u8],
        len: u64,
        d: &mut Desc,
    ) -> Result<(u64, Option<Span>), OpenError> {
        last_pages(&mut self.streams, tail, &mut self.chained);
        let mut duration = 0;
        for (i, s) in self.streams.iter().enumerate() {
            let id = i as u32 + 1;
            let ident = d.arena.get(s.ident.range()).unwrap_or_default();
            let last = tail.get(s.last.clone()).unwrap_or_default();
            let ns = stream_duration_ns(ident, last, s.serial).unwrap_or(0);
            let mut t = TrackDesc::new(id, TrackKind::Audio, s.mapping.family());
            if !form(s.mapping, ident, &mut t) {
                d.skip(u64::from(id), s.mapping.family(), SkipWhy::BadHead);
                continue;
            }
            let head = match xiph(s.mapping) {
                true => laced(d, [s.ident, s.rest[0], s.rest[1]]),
                false => s.ident,
            };
            (t.stream, t.head, t.language, t.title) = (s.serial, head, s.language, s.title);
            t.duration_ns = ns;
            // the last granule of Opus and Vorbis ends the real audio (RFC 7845 4.4, Vorbis I A.2)
            if !self.chained && s.eos && matches!(s.mapping, Mapping::Opus | Mapping::Vorbis) {
                t.audio_end_ns = ns;
            }
            duration = duration.max(ns);
            d.push(t);
            if let (Some(t), Some(layout)) = (d.tracks.last_mut(), s.layout) {
                t.layout = layout;
            }
        }
        if d.tracks.is_empty() {
            return Err(OpenError::NoStreams);
        }
        if let [t] = &mut d.tracks[..]
            && t.duration_ns > 0
        {
            let bps = u128::from(len) * 8 * 1_000_000_000 / u128::from(t.duration_ns);
            t.bitrate = bps.min(u128::from(u64::MAX)) as u64;
        }
        let comment = self.streams.iter().find_map(|s| s.comment);
        Ok((duration, comment))
    }
}

/// Each stream's last page in `tail` that ends a packet, in one pass from the end.
fn last_pages(streams: &mut [Stream], tail: &[u8], chained: &mut bool) {
    let Some(end) = tail.len().checked_sub(CAPTURE_PATTERN.len()) else { return };
    let (mut left, mut spent) = (streams.len(), 0usize);
    for start in (0..=end).rev() {
        if left == 0 {
            return;
        }
        if tail.get(start..start + CAPTURE_PATTERN.len()) != Some(&CAPTURE_PATTERN[..]) {
            continue;
        }
        let page = match PageHeader::parse(&tail[start..]) {
            Ok(page) => page,
            Err(PageError::BadCrc { len, .. }) => {
                spent += len;
                if spent > TAIL_CRC_MAX {
                    return;
                }
                continue;
            }
            Err(_) => continue,
        };
        if page.n_segments() == 0 || page.granule_position() == GRANULE_NONE {
            continue;
        }
        let serial = page.serial();
        // A later link can continue on the same pad past the first serial's end.
        let Some(stream) = streams.iter_mut().find(|s| s.serial == serial) else {
            *chained = true;
            continue;
        };
        if stream.last.is_empty() {
            stream.eos = page.is_eos();
            stream.last = start..start + page.len();
            left -= 1;
        }
    }
}
