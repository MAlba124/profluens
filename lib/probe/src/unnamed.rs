//! Whether a stream without a [`crate::TrackDesc`] may be sound.

use profluens_containers::mp4::boxes::{self, FourCc, boxtype};
use profluens_containers::mpegts::{Config, Demux, Event, Media, StreamInfo, media_of};
use profluens_containers::tsdemux::{limits, pick::program_of};

use crate::{Kind, Opened};

const FLV_AUDIO: u64 = 2;
const HDMV: u32 = u32::from_be_bytes(*b"HDMV");
const CUEI: u32 = u32::from_be_bytes(*b"CUEI");
const KLVA: u32 = u32::from_be_bytes(*b"KLVA");
const VANC: u32 = u32::from_be_bytes(*b"VANC");

/// See [`Opened::only_audio_is_unnamed`].
pub(crate) fn may_be_audio(opened: &Opened) -> bool {
    let mut skipped = opened.skipped.iter().map(|stream| stream.id);
    match opened.kind {
        Kind::Mp4 => mp4_has_sound(&opened.head),
        Kind::Ts => skipped.next().is_some() && ts_may_have_sound(&opened.head),
        Kind::Flv => skipped.any(|id| id == FLV_AUDIO),
        // video, system and metadata stream ids of ISO/IEC 13818-1 table 2-22
        Kind::Ps => skipped.any(|key| !matches!(key >> 8, 0xe0..=0xf9 | 0xfc)),
        _ => false,
    }
}

fn child(data: &[u8], kind: FourCc) -> Option<&[u8]> {
    Some(boxes::find_child(data, kind).ok()??.body(data))
}

fn mp4_has_sound(head: &[u8]) -> bool {
    let mut traks = child(head, boxtype::MOOV).unwrap_or_default();
    while let Ok(Some(trak)) = boxes::find_child(traks, boxtype::TRAK) {
        let handler =
            child(trak.body(traks), boxtype::MDIA).and_then(|mdia| child(mdia, boxtype::HDLR));
        if handler.and_then(|body| body.get(8..12)) == Some(b"soun") {
            return true;
        }
        traks = &traks[trak.end..];
    }
    false
}

fn ts_may_have_sound(head: &[u8]) -> bool {
    let Ok(mut demux) = Demux::new(Config { limits: limits(), select_all: false }) else {
        return true;
    };
    let Some(number) = program_of(head) else { return true };
    demux.only(number);
    let mut unread = head;
    while let Some(event) = demux.poll(&mut unread) {
        if let Event::Pmt { program, streams } = event {
            return streams
                .iter()
                .any(|stream| ts_stream_may_be_sound(program.registration, stream));
        }
    }
    true
}

fn ts_stream_may_be_sound(program: u32, stream: &StreamInfo) -> bool {
    match (media_of(stream.codec), stream.stream_type) {
        (Media::Audio, _) => true,
        (Media::Video | Media::Subtitle | Media::Metadata, _) => false,
        // sections, metadata, text and video of ISO/IEC 13818-1 table 2-34, then VC-1
        (_, 0x05 | 0x0a..=0x0d | 0x13..=0x19 | 0x1d..=0x2b | 0x33 | 0xea) => false,
        // Blu-ray graphics and text
        (_, 0x90..=0x92) if [program, stream.registration].contains(&HDMV) => false,
        // SCTE 35 cues, DTS-HD on a Blu-ray
        (_, 0x86) if program == CUEI => false,
        _ => !matches!(stream.registration, CUEI | KLVA | VANC),
    }
}

#[cfg(test)]
mod tests;
