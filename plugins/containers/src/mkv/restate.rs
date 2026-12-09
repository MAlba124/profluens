//! What a track's TrackEntry states, kept per track so a later announcement is weighed against
//! the written header. Core installs a new format on the pad before the event runs, so the pad's
//! negotiated format is never the reference.

#[cfg(feature = "mkv_mux")]
use profluens_core::buffer::{Buffer, BufferFlags};
#[cfg(feature = "mkv_mux")]
use profluens_core::ctx::Ctx;
#[cfg(feature = "mkv_mux")]
use profluens_core::format::{FixedFormat, Value};
#[cfg(feature = "mkv_mux")]
use profluens_core::id::FormatId;

#[cfg(feature = "mkv_mux")]
use crate::mkv::error::HeaderChange;
#[cfg(feature = "mkv_mux")]
use crate::mkv::writer::ColourConfig;

/// How a track's codec head travels in band ahead of its frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Head {
    /// None, or one rebuilt from the stream (Annex B, AV1).
    #[default]
    None,
    /// An avcC record (ISO/IEC 14496-15 section 5.3.3.1).
    Avcc,
    /// An hvcC record (ISO/IEC 14496-15 section 8.3.3.1).
    Hvcc,
    #[cfg(feature = "mkv_mux")]
    Flac,
    #[cfg(feature = "mkv_mux")]
    Opus,
    /// A bare AudioSpecificConfig, known only by its HEADER flag.
    #[cfg(feature = "mkv_mux")]
    Aac,
}

impl Head {
    #[cfg(feature = "mkv_mux")]
    fn of(family: &str) -> Head {
        match family {
            "h264/avcc" => Head::Avcc,
            "h265/hvcc" => Head::Hvcc,
            "flac" => Head::Flac,
            "opus" => Head::Opus,
            "aac" => Head::Aac,
            _ => Head::None,
        }
    }

    /// Whether a buffer flagged as a header is this head. A record by its version alone, readers
    /// ignore the reserved bits and some writers leave them clear.
    #[cfg(feature = "mkv_mux")]
    fn opens(self, data: &[u8]) -> bool {
        match self {
            Head::Avcc | Head::Hvcc => data.first() == Some(&1),
            _ => self.leads(data),
        }
    }

    /// Whether an unflagged `data` opens as this head does. A record by its version and reserved
    /// bits.
    pub(crate) fn leads(self, data: &[u8]) -> bool {
        let ones = |at: usize, mask: u8| data.get(at).is_some_and(|b| b & mask == mask);
        match self {
            Head::Avcc => data.first() == Some(&1) && ones(4, 0xFC) && ones(5, 0xE0),
            Head::Hvcc => {
                let reserved = [(13, 0xF0), (15, 0xFC), (16, 0xFC), (17, 0xF8), (18, 0xF8)];
                data.first() == Some(&1) && reserved.iter().all(|(at, mask)| ones(*at, *mask))
            }
            #[cfg(feature = "mkv_mux")]
            Head::Flac => data.starts_with(b"fLaC"),
            #[cfg(feature = "mkv_mux")]
            Head::Opus => data.starts_with(b"OpusHead"),
            Head::None => false,
            #[cfg(feature = "mkv_mux")]
            Head::Aac => false,
        }
    }
}

/// A field as stated, as restated, and the change it would be.
#[cfg(feature = "mkv_mux")]
type FieldCheck = (Option<i64>, Option<i64>, fn(i64, i64) -> HeaderChange);

/// The announced fields a TrackEntry states. The duration is the Segment's, patched at the end.
#[cfg(feature = "mkv_mux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stated {
    family: FormatId,
    head: Head,
    width: Option<i64>,
    height: Option<i64>,
    rate: Option<i64>,
    channels: Option<i64>,
    delay: Option<i64>,
    colour: Option<ColourConfig>,
}

#[cfg(feature = "mkv_mux")]
impl Stated {
    pub(crate) fn of(ctx: &Ctx, format: &FixedFormat) -> Stated {
        let int = |name: &str| match ctx.field_id(name).and_then(|id| format.get(id)) {
            Some(Value::Int(value)) => Some(value),
            _ => None,
        };
        Stated {
            family: format.family,
            head: Head::of(ctx.family_name(format.family).unwrap_or_default()),
            width: int("width"),
            height: int("height"),
            rate: int("rate"),
            channels: int("channels"),
            delay: int(crate::mkv::codec::FIELD_DELAY),
            colour: crate::mkv::color_map::colour_from_format(ctx, format),
        }
    }

    /// The first field `next` states otherwise. One only one of them states changes nothing.
    fn change(&self, next: &Stated, name: impl Fn(FormatId) -> Box<str>) -> Option<HeaderChange> {
        if next.family != self.family {
            return Some(HeaderChange::Codec { from: name(self.family), to: name(next.family) });
        }
        let differs = |was: Option<i64>, now: Option<i64>| was.zip(now).filter(|(w, n)| w != n);
        let fields: [FieldCheck; 5] = [
            (self.width, next.width, |from, to| HeaderChange::Width { from, to }),
            (self.height, next.height, |from, to| HeaderChange::Height { from, to }),
            (self.rate, next.rate, |from, to| HeaderChange::SampleRate { from, to }),
            (self.channels, next.channels, |from, to| HeaderChange::Channels { from, to }),
            (self.delay, next.delay, |from, to| HeaderChange::CodecDelay { from, to }),
        ];
        for (was, now, change) in fields {
            if let Some((from, to)) = differs(was, now) {
                return Some(change(from, to));
            }
        }
        let colour = self.colour.zip(next.colour).is_some_and(|(was, now)| was != now);
        colour.then_some(HeaderChange::Colour)
    }
}

/// What a later announcement leaves a track to do.
#[cfg(feature = "mkv_mux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Restated {
    /// It changes nothing the TrackEntry states.
    Same,
    /// It changes what a track not yet built will state, so the track is configured again.
    Rebuild,
}

/// One track's guard, the announcement its TrackEntry was built from and whether a restatement
/// left its codec head due in band.
#[cfg(feature = "mkv_mux")]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Guard {
    stated: Option<Stated>,
    head_due: bool,
}

#[cfg(feature = "mkv_mux")]
impl Guard {
    pub(crate) fn built(stated: Stated) -> Guard {
        Guard { stated: Some(stated), head_due: false }
    }

    /// A later announcement, the head it brings is due either way. A change is the error once
    /// the track is `built`, before that the track is configured again from `next`.
    pub(crate) fn restated(
        &mut self,
        ctx: &Ctx,
        next: Stated,
        built: bool,
    ) -> Result<Restated, HeaderChange> {
        let Some(stated) = self.stated.as_ref() else {
            // A track given whole at construction, its first announcement is the reference.
            self.stated = Some(next);
            return Ok(Restated::Same);
        };
        let name = |family| ctx.family_name(family).unwrap_or("?").into();
        let change = stated.change(&next, name);
        self.head_due |= next.head != Head::None;
        match change {
            None => Ok(Restated::Same),
            Some(change) if built => Err(change),
            Some(_) => {
                self.stated = Some(next);
                Ok(Restated::Rebuild)
            }
        }
    }

    /// `true` when `buf` writes nothing, a header packet that is not the head (OpusTags, FLAC
    /// metadata) or the head repeating `written`. A head that differs is the error. Unflagged, a
    /// head is only one an encoder sends unstamped behind a restatement. Due holds past frames
    /// queued ahead of the announcement, a fan-in muxer is told a pad's events before them.
    pub(crate) fn repeat(&mut self, buf: &Buffer, written: &[u8]) -> Result<bool, HeaderChange> {
        let head = self.stated.as_ref().map_or(Head::None, |stated| stated.head);
        let data = buf.memory.data();
        let flagged = buf.flags.contains(BufferFlags::HEADER);
        let is_head = match head {
            Head::None => return Ok(false),
            Head::Aac => flagged,
            _ if flagged && !head.opens(data) => return Ok(true),
            _ => flagged || self.head_due && buf.pts.is_none() && head.leads(data),
        };
        if !is_head {
            return Ok(false);
        }
        self.head_due = false;
        // A FLAC head may span buffers, its first holds STREAMINFO.
        let repeats = data == written || head == Head::Flac && written.starts_with(data);
        if repeats {
            return Ok(true);
        }
        Err(HeaderChange::CodecPrivate { from: written.len(), to: data.len() })
    }
}

#[cfg(all(test, feature = "mkv_mux"))]
mod tests {
    use super::*;

    fn stated(width: Option<i64>, colour: Option<ColourConfig>) -> Stated {
        Stated {
            family: FormatId(3),
            head: Head::Avcc,
            width,
            height: Some(240),
            rate: None,
            channels: None,
            delay: None,
            colour,
        }
    }

    #[test]
    fn only_a_field_both_state_can_change() {
        let name = |_: FormatId| -> Box<str> { "avcc".into() };
        let was = stated(Some(320), None);
        assert_eq!(was.change(&stated(Some(320), None), name), None);
        assert_eq!(was.change(&stated(None, None), name), None, "a field left out");
        assert_eq!(
            was.change(&stated(Some(640), None), name),
            Some(HeaderChange::Width { from: 320, to: 640 })
        );
        let hlg = ColourConfig { transfer: 18, ..ColourConfig::default() };
        assert_eq!(was.change(&stated(Some(320), Some(hlg)), name), None, "none was stated");
        let pq = ColourConfig { transfer: 16, ..ColourConfig::default() };
        let tagged = stated(Some(320), Some(hlg));
        assert_eq!(tagged.change(&stated(Some(320), Some(pq)), name), Some(HeaderChange::Colour));
        let other = Stated { family: FormatId(4), ..was };
        assert!(matches!(was.change(&other, name), Some(HeaderChange::Codec { .. })));
    }

    #[test]
    fn leads_tells_each_head_by_its_opening() {
        let avcc = [1, 0x42, 0xC0, 0x1E, 0xFF, 0xE1, 0, 5];
        assert!(Head::Avcc.leads(&avcc) && !Head::Avcc.leads(&[0, 0, 0, 4]));
        let clear = [1, 0x10, 0x41, 0x06, 0x03, 0x01];
        assert!(!Head::Avcc.leads(&clear) && Head::Avcc.opens(&clear), "reserved bits clear");
        let mut hvcc = [0u8; 23];
        hvcc[0] = 1;
        (hvcc[13], hvcc[15], hvcc[16], hvcc[17], hvcc[18]) = (0xF0, 0xFC, 0xFD, 0xF8, 0xF8);
        assert!(Head::Hvcc.leads(&hvcc) && !Head::Hvcc.leads(&avcc));
        assert!(Head::Flac.leads(b"fLaC\0") && !Head::Flac.leads(&[0xFF, 0xF8]));
        assert!(Head::Opus.leads(b"OpusHead\x01") && !Head::Opus.leads(&[0xFC]));
        assert!(!Head::Aac.leads(&[0x11, 0x90]) && !Head::None.leads(&[1]));
    }
}
