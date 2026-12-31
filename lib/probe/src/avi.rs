use profluens_containers::avi::{
    AviError, MoviLocation, StreamKind, family_for, first_chunk_of, head_ahead, head_in,
    probe_header,
};

use crate::{Desc, OpenError, SkipWhy, TrackDesc, TrackKind, id_of};

/// Bytes read past `movi` for the head of a stream whose `strf` carries none, the
/// first video chunk's start lies within them in a file XviD or ffmpeg wrote.
pub(crate) const HEAD_WINDOW: u64 = 64 << 10;

/// Whether a described track has no VOL or parameter sets in its head where its family needs
/// them, XviD and x264 files keep them in the first key chunk only.
pub(crate) fn wants_head(d: &Desc) -> bool {
    d.tracks.iter().any(|t| headless(d, t))
}

fn headless(d: &Desc, t: &TrackDesc) -> bool {
    matches!(t.family, "mpeg4/asp" | "h264/annexb") && head_in(t.family, head_of(d, t)).is_empty()
}

fn head_of<'a>(d: &'a Desc, t: &TrackDesc) -> &'a [u8] {
    d.arena.get(t.head.range()).unwrap_or_default()
}

/// The head of each such track from `movi`, the bytes behind the list's four-CC.
/// Whether every one was found or ruled out, a chunk cut by the slice's end decides nothing.
pub(crate) fn head_from_movi(movi: &[u8], d: &mut Desc) -> bool {
    let mut settled = true;
    for i in 0..d.tracks.len() {
        let t = &d.tracks[i];
        if !headless(d, t) {
            continue;
        }
        let Some(chunk) = first_chunk_of(movi, t.stream as usize) else {
            settled = false;
            continue;
        };
        let head = head_ahead(t.family, chunk);
        if head.is_empty() {
            settled = false;
            continue;
        }
        d.tracks[i].head = d.put(&head);
    }
    settled
}

/// The head's length through the `movi` four-CC when `window` holds it, the head
/// [`crate::sniff::head::AviHeadAt`] reads then.
pub(crate) fn movi_in(window: &[u8], max: usize) -> Option<usize> {
    let window = &window[..window.len().min(max)];
    window.windows(4).position(|w| w == b"movi").map(|p| p + 4)
}

/// The streams of the head through `movi`, the duration `avih` and `strh` state and where the
/// `movi` list lies.
pub(crate) fn describe(
    head: &[u8],
    d: &mut Desc,
) -> Result<(u64, Option<MoviLocation>), OpenError> {
    let (h, movi) = probe_header(head).map_err(|e| match e {
        AviError::NotAvi => OpenError::NoStreams,
        _ => OpenError::Malformed { at: 0 },
    })?;
    for s in &h.streams {
        let family = family_for(s);
        let Some(id) = id_of(s.index as u64 + 1) else {
            d.skip(s.index as u64 + 1, family, SkipWhy::TooLarge);
            continue;
        };
        let kind = match s.kind {
            StreamKind::Video => TrackKind::Video,
            StreamKind::Audio => TrackKind::Audio,
            StreamKind::Other => TrackKind::Other,
        };
        let mut out = TrackDesc::new(id, kind, family);
        out.stream = s.index as u32;
        out.head = d.put(s.codec_head());
        out.title = d.put(s.name.as_bytes());
        out.channels = s.channels;
        if kind == TrackKind::Audio {
            out.rate = s.samples_per_sec;
            out.depth = s.valid_bits().min(255) as u8;
            out.bitrate = u64::from(s.avg_bytes_per_sec) * 8;
            out.mpeg_layer = match (s.format_tag, s.strf.get(18..20)) {
                (0x0055, _) => 3,
                // the fwHeadLayer of an MPEG1WAVEFORMAT, a bit a layer
                (0x0050, Some(&[layer @ (1 | 2), 0])) => layer,
                (0x0050, Some(&[4, 0])) => 3,
                _ => 0,
            };
        }
        (out.width, out.height) = (s.width, s.height);
        if kind == TrackKind::Video {
            out.frame_ns = s.sample_duration_ns().unwrap_or(0);
        }
        d.push(out);
        // PCM speakers are the WAVEFORMATEXTENSIBLE mask's, `Desc::push` reads codec heads only
        if let Some(t) = d.tracks.last_mut().filter(|t| t.family == "audio/raw") {
            t.layout = s.layout();
        }
    }
    if d.tracks.is_empty() {
        return Err(OpenError::NoStreams);
    }
    Ok((h.duration_ns().unwrap_or(0), movi))
}
