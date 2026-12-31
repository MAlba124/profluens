use profluens_containers::bare::{BareHead, Codec, RawTags};

use crate::{Desc, TrackDesc, TrackKind, layout};

/// The one track of a bare FLAC, MP3, ADTS, AC-3, E-AC-3 or DTS file, or of a WAV file's PCM.
pub(crate) fn describe(h: &BareHead, raw: &RawTags, d: &mut Desc) {
    let mut t = TrackDesc::new(1, TrackKind::Audio, h.family);
    t.head = d.put(&h.head);
    t.channels = u16::from(h.channels());
    t.rate = h.rate;
    t.depth = h.depth();
    t.bitrate = u64::from(h.bitrate());
    // the LAME encoder delay, the stamps are not trimmed by it
    t.delay_ns = h.ns(u64::from(h.gapless.0)).max(0) as u64;
    t.duration_ns = h.duration_ns.max(0) as u64;
    t.audio_end_ns = h.audio_end_ns();
    if let Codec::Mpa { stream } = h.codec {
        t.mpeg_layer = stream.layer;
    }
    d.push(t);
    let Some(t) = d.tracks.last_mut() else { return };
    // `Desc::push` reads codec heads only, a FLAC's comments are not in its head
    let channels = u32::from(t.channels);
    let said = raw.comment_blocks().find_map(|comment| layout::of_comment(comment, channels));
    match (said, h.layout()) {
        (Some(layout), _) => t.layout = layout,
        // a WAVE header states its speakers
        (None, layout) if layout > 0 => t.layout = layout,
        _ => {}
    }
}
