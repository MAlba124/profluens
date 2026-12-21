//! Subtitle cue sink accepting `subtitle/cue-ir` buffers and maintaining active timed cues.
//!
//! Cue timestamps (`ActiveCue::start` and `end`) are stored in pipeline stream time with any
//! active subtitle offset applied. Use `Player::active_cues()` or `Player::fill_active_cues()`
//! to query cues using item-relative playback time.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::SinkPad;
use profluens_core::time::Timestamp;
use profluens_subparse::ir::{CUE_IR_FAMILY, CueIr};

pub const MULTI_CUE_FAMILY: &str = "subtitle/cue-track";
/// 8-byte aligned track header `[track_id: u32 LE, reserved: u32]` preserving `CueIr::ALIGN`.
pub const MULTI_CUE_HEADER_BYTES: usize = 8;

static OFFERS: [OfferDesc; 3] =
    [OfferDesc::any(MULTI_CUE_FAMILY), OfferDesc::any(CUE_IR_FAMILY), OfferDesc::any("bytes")];
static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];

// Cold registry descriptor.
#[allow(clippy::disallowed_methods)]
pub static DESC: ElementDesc = ElementDesc {
    name: "cuesink",
    sinks: &SINKS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(CueSink::new().0)),
    io: false,
    couplings: &[],
};

const MAX_RETAINED_CUES_PER_TRACK: usize = 64;
/// Retain 30 seconds of past cues so in-RAM LocalBack rewinds and instant track switches work.
const CUE_HISTORY_NS: u64 = 30 * 1_000_000_000;
/// Lead window for multi-track subtitle delivery so tracks never head-of-line block each other.
const MULTI_TRACK_LEAD_NS: u64 = 1_000_000_000;

const TRACK_ANY: u64 = u64::MAX;
const TRACK_OFF: u64 = u64::MAX - 1;
const TRACK_DEFAULT: u32 = 0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveCue {
    pub start: Timestamp,
    pub end: Timestamp,
    pub text: String,
}

impl ActiveCue {
    pub fn is_active_at(&self, position: Timestamp) -> bool {
        if position.is_none() || self.start.is_none() {
            return false;
        }
        if position < self.start {
            return false;
        }
        if self.end.is_none() {
            return true;
        }
        position < self.end
    }
}

#[derive(Clone, Debug)]
struct StoredCue {
    track_id: u32,
    raw_start: Timestamp,
    raw_end: Timestamp,
    cue: ActiveCue,
}

struct BoardInner {
    cues: Vec<StoredCue>,
    offset_ns: i64,
}

struct BoardState {
    inner: Mutex<BoardInner>,
    seq: AtomicU64,
    active_track: AtomicU64,
}

fn shift_timestamp(pts: Timestamp, offset_ns: i64) -> Timestamp {
    if pts.is_none() {
        return Timestamp::NONE;
    }
    let shifted = i128::from(pts.0) + i128::from(offset_ns);
    if shifted <= 0 {
        Timestamp::ZERO
    } else if shifted >= i128::from(Timestamp::MAX.0) {
        Timestamp::MAX
    } else {
        Timestamp::from_nanos(shifted as u64)
    }
}

#[derive(Clone)]
pub struct CueBoard {
    state: Arc<BoardState>,
}

impl CueBoard {
    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    pub fn new() -> Self {
        Self {
            state: Arc::new(BoardState {
                inner: Mutex::new(BoardInner { cues: Vec::new(), offset_ns: 0 }),
                seq: AtomicU64::new(0),
                active_track: AtomicU64::new(TRACK_ANY),
            }),
        }
    }

    pub fn seq(&self) -> u64 {
        self.state.seq.load(Ordering::Acquire)
    }

    /// Selects which subtitle track `fill_active` returns (`None` disables subtitles).
    pub fn set_active_track(&self, track_id: Option<u32>) {
        let encoded = track_id.map_or(TRACK_OFF, u64::from);
        let prev = self.state.active_track.swap(encoded, Ordering::AcqRel);
        if prev != encoded {
            self.state.seq.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Returns the currently selected subtitle track ID, or `None` when off or wildcard.
    pub fn active_track(&self) -> Option<u32> {
        let raw = self.state.active_track.load(Ordering::Acquire);
        if raw == TRACK_ANY || raw == TRACK_OFF { None } else { Some(raw as u32) }
    }

    fn matches_track(active: u64, track_id: u32) -> bool {
        active == TRACK_ANY || u64::from(track_id) == active
    }

    /// Reuses `out` to collect all cues active at pipeline timestamp `position`.
    pub fn fill_active(&self, position: Timestamp, out: &mut Vec<ActiveCue>) {
        out.clear();
        let active = self.state.active_track.load(Ordering::Acquire);
        if active == TRACK_OFF {
            return;
        }
        let guard = self.state.inner.lock().unwrap_or_else(|err| err.into_inner());
        for stored in &guard.cues {
            if Self::matches_track(active, stored.track_id) && stored.cue.is_active_at(position) {
                out.push(stored.cue.clone());
            }
        }
    }

    /// Visits active cues at pipeline timestamp `position` without allocating a `Vec`.
    pub fn visit_active(&self, position: Timestamp, mut visit: impl FnMut(&ActiveCue)) {
        let active = self.state.active_track.load(Ordering::Acquire);
        if active == TRACK_OFF {
            return;
        }
        let guard = self.state.inner.lock().unwrap_or_else(|err| err.into_inner());
        for stored in &guard.cues {
            if Self::matches_track(active, stored.track_id) && stored.cue.is_active_at(position) {
                visit(&stored.cue);
            }
        }
    }

    // Convenience UI read helper.
    #[allow(clippy::disallowed_methods)]
    pub fn active_at(&self, position: Timestamp) -> Vec<ActiveCue> {
        let mut out = Vec::new();
        self.fill_active(position, &mut out);
        out
    }

    pub fn clear(&self) {
        let mut guard = self.state.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.cues.clear();
        self.state.seq.fetch_add(1, Ordering::AcqRel);
    }

    fn set_offset(&self, offset_ns: i64) {
        let mut guard = self.state.inner.lock().unwrap_or_else(|err| err.into_inner());
        if guard.offset_ns == offset_ns {
            return;
        }
        guard.offset_ns = offset_ns;
        for stored in &mut guard.cues {
            stored.cue.start = shift_timestamp(stored.raw_start, offset_ns);
            stored.cue.end = shift_timestamp(stored.raw_end, offset_ns);
        }
        self.state.seq.fetch_add(1, Ordering::AcqRel);
    }

    fn close_open_cues(&self, track_id: u32, raw_end: Timestamp) {
        if raw_end.is_none() {
            return;
        }
        let mut guard = self.state.inner.lock().unwrap_or_else(|err| err.into_inner());
        let offset_ns = guard.offset_ns;
        let shifted_end = shift_timestamp(raw_end, offset_ns);
        let mut changed = false;
        for existing in &mut guard.cues {
            if existing.track_id == track_id
                && existing.raw_end.is_none()
                && existing.raw_start <= raw_end
            {
                existing.raw_end = raw_end;
                existing.cue.end = shifted_end;
                changed = true;
            }
        }
        if changed {
            self.state.seq.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn push_raw(&self, track_id: u32, raw_start: Timestamp, raw_end: Timestamp, text: String) {
        if raw_start.is_none() {
            return;
        }
        let mut guard = self.state.inner.lock().unwrap_or_else(|err| err.into_inner());
        let offset_ns = guard.offset_ns;
        let shifted_start = shift_timestamp(raw_start, offset_ns);
        let shifted_end = shift_timestamp(raw_end, offset_ns);

        // Close any earlier open-ended cue on the same track at the start of the new cue.
        for existing in &mut guard.cues {
            if existing.track_id == track_id
                && existing.raw_end.is_none()
                && existing.raw_start < raw_start
            {
                existing.raw_end = raw_start;
                existing.cue.end = shifted_start;
            }
        }

        // Retain recent history per track so LocalBack rewinds and instant track switches work.
        let history_cutoff = shifted_start.saturating_sub(Timestamp::from_nanos(CUE_HISTORY_NS));
        guard.cues.retain(|existing| {
            existing.track_id != track_id
                || existing.cue.end.is_none()
                || existing.cue.end > history_cutoff
        });

        let track_count = guard.cues.iter().filter(|entry| entry.track_id == track_id).count();
        if track_count >= MAX_RETAINED_CUES_PER_TRACK
            && let Some(evict_idx) = guard
                .cues
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.track_id == track_id)
                .min_by_key(|(_, entry)| {
                    if entry.cue.end.is_some() {
                        (0u8, entry.cue.end.0)
                    } else {
                        (1u8, entry.cue.start.0)
                    }
                })
                .map(|(idx, _)| idx)
        {
            guard.cues.remove(evict_idx);
        }

        guard.cues.push(StoredCue {
            track_id,
            raw_start,
            raw_end,
            cue: ActiveCue { start: shifted_start, end: shifted_end, text },
        });
        self.state.seq.fetch_add(1, Ordering::AcqRel);
    }
}

impl Default for CueBoard {
    fn default() -> Self {
        Self::new()
    }
}

pub struct CueSink {
    board: CueBoard,
    offset_ns: i64,
    fresh: bool,
    multi_track: bool,
}

impl CueSink {
    pub const IN: SinkPad = SinkPad(0);

    pub fn new() -> (Self, CueBoard) {
        let board = CueBoard::new();
        (Self { board: board.clone(), offset_ns: 0, fresh: false, multi_track: false }, board)
    }

    fn refresh_mode(&mut self, ctx: &Ctx) {
        self.multi_track =
            ctx.negotiated_sink(Self::IN).and_then(|fixed| ctx.family_name(fixed.family))
                == Some(MULTI_CUE_FAMILY);
    }
}

impl Element for CueSink {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.offset_ns = 0;
        self.fresh = true;
        self.refresh_mode(ctx);
        self.board.set_offset(0);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(front) = inputs.front() {
            if front.pts.is_none() {
                inputs.pop();
                continue;
            }
            let effective_start = shift_timestamp(front.pts, self.offset_ns);
            let is_open_ended = front.duration.is_none() || front.duration == Timestamp::ZERO;
            // Open-ended cues remain active across a seek point until closed by a later cue
            // (SK-N7).
            if !is_open_ended && ctx.before_presentation(effective_start, front.duration) {
                inputs.pop();
                continue;
            }
            let due_pts = if self.multi_track {
                front.pts.saturating_sub(Timestamp::from_nanos(MULTI_TRACK_LEAD_NS))
            } else {
                front.pts
            };
            let ready = if self.fresh {
                self.fresh = false;
                true
            } else {
                ctx.due(due_pts)
            };
            if !ready {
                break;
            }
            let Some(buf) = inputs.pop() else {
                break;
            };
            let (track_id, payload) = if self.multi_track {
                let data = buf.memory.data();
                if data.len() < MULTI_CUE_HEADER_BYTES {
                    continue;
                }
                let id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                (id, &data[MULTI_CUE_HEADER_BYTES..])
            } else {
                (TRACK_DEFAULT, buf.memory.data())
            };
            if let Some(text) = decode_cue_text(payload) {
                let raw_end = if buf.duration.is_some() && buf.duration != Timestamp::ZERO {
                    buf.pts.saturating_add(buf.duration)
                } else {
                    Timestamp::NONE
                };
                self.board.push_raw(track_id, buf.pts, raw_end, text);
            } else {
                // Empty clear cue closes any preceding open-ended cue at buf.pts (SK-N7).
                self.board.close_open_cues(track_id, buf.pts);
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(_) => self.refresh_mode(ctx),
            Event::FlushStart => {
                self.fresh = true;
                self.board.clear();
            }
            Event::SkippedTo { .. } => {
                self.fresh = true;
            }
            Event::Offset { by } => {
                self.offset_ns = *by;
                self.board.set_offset(*by);
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.fresh = false;
        self.board.clear();
    }
}

// Sparse subtitle event path, one allocation per visible cue.
#[allow(clippy::disallowed_methods)]
fn decode_cue_text(payload: &[u8]) -> Option<String> {
    if let Ok(cue_ir) = CueIr::parse(payload) {
        let mut out = String::with_capacity(cue_ir.text_len());
        for (line_idx, line) in cue_ir.lines().iter().enumerate() {
            if line_idx > 0 {
                out.push('\n');
            }
            for span in cue_ir.line_spans(line) {
                out.push_str(cue_ir.span_text(span));
            }
        }
        return if out.is_empty() { None } else { Some(out) };
    }
    let fallback = std::str::from_utf8(payload).ok()?.trim();
    if fallback.is_empty() { None } else { Some(fallback.to_string()) }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_core::harness::Harness;
    use profluens_subparse::ir::CueBuilder;

    fn wire_text(text: &str) -> Vec<u8> {
        let mut builder = CueBuilder::new();
        builder.plain_text(text);
        builder.to_vec()
    }

    #[test]
    fn cue_sink_parses_cue_ir_and_respects_timing_and_flush() {
        let (sink, board) = CueSink::new();
        let mut harness = Harness::new(sink);

        // Prime past initial fresh flag.
        let mut first = harness.alloc(&wire_text("Intro"));
        first.pts = Timestamp::ZERO;
        first.duration = Timestamp::from_millis(20);
        harness.push(first).unwrap();

        let mut buf = harness.alloc(&wire_text("Hello\nWorld"));
        buf.pts = Timestamp::from_millis(100);
        buf.duration = Timestamp::from_millis(500);
        harness.push(buf).unwrap();

        assert!(board.active_at(Timestamp::from_millis(50)).is_empty());

        harness.clock().advance(Timestamp::from_millis(100));
        harness.crank().unwrap();

        let mut reused = Vec::new();
        board.fill_active(Timestamp::from_millis(200), &mut reused);
        assert_eq!(reused.len(), 1);
        assert_eq!(reused[0].text, "Hello\nWorld");
        assert!(board.active_at(Timestamp::from_millis(700)).is_empty());

        harness.push_event(Event::FlushStart).unwrap();
        assert!(board.active_at(Timestamp::from_millis(200)).is_empty());
    }

    #[test]
    fn offset_shifts_stored_and_incoming_cues_and_paused_skip_presents_fresh_cue() {
        let (sink, board) = CueSink::new();
        let mut harness = Harness::new(sink);

        let mut buf = harness.alloc(&wire_text("Line A"));
        buf.pts = Timestamp::from_secs(10);
        buf.duration = Timestamp::from_secs(1);
        harness.push(buf).unwrap();
        assert_eq!(board.active_at(Timestamp::from_millis(10_500)).len(), 1);

        // Positive +2s delay moves [10s, 11s) to [12s, 13s).
        harness.push_event(Event::Offset { by: 2_000_000_000 }).unwrap();
        assert!(board.active_at(Timestamp::from_millis(10_500)).is_empty());
        assert_eq!(board.active_at(Timestamp::from_millis(12_500)).len(), 1);

        // Negative -3s delay moves [10s, 11s) to [7s, 8s).
        harness.push_event(Event::Offset { by: -3_000_000_000 }).unwrap();
        assert_eq!(board.active_at(Timestamp::from_millis(7_500)).len(), 1);

        // SkippedTo arms fresh so a cue at the target shows immediately without clock advance.
        harness.skip_to(Timestamp::from_secs(20)).unwrap();
        let mut late = harness.alloc(&wire_text("Skipped"));
        late.pts = Timestamp::from_secs(23);
        late.duration = Timestamp::from_secs(2);
        harness.push(late).unwrap();
        // Raw 23s with -3s offset = 20s..22s.
        assert_eq!(board.active_at(Timestamp::from_millis(20_500)).len(), 1);
    }

    #[test]
    fn open_ended_zero_duration_none_pts_and_eviction_edge_cases() {
        let (sink, board) = CueSink::new();
        let mut harness = Harness::new(sink);
        harness.clock().advance(Timestamp::from_secs(100));

        // Zero duration treated as open-ended and closed by next cue.
        let mut open = harness.alloc(&wire_text("Open"));
        open.pts = Timestamp::from_secs(1);
        open.duration = Timestamp::ZERO;
        harness.push(open).unwrap();
        assert_eq!(board.active_at(Timestamp::from_secs(5)).len(), 1);

        let mut next = harness.alloc(&wire_text("Next"));
        next.pts = Timestamp::from_secs(4);
        next.duration = Timestamp::from_secs(2);
        harness.push(next).unwrap();
        assert_eq!(board.active_at(Timestamp::from_secs(2))[0].text, "Open");
        assert_eq!(board.active_at(Timestamp::from_secs(5)).len(), 1);
        assert_eq!(board.active_at(Timestamp::from_secs(5))[0].text, "Next");

        // NONE pts is ignored without wiping existing cues.
        let mut bad = harness.alloc(&wire_text("Bad"));
        bad.pts = Timestamp::NONE;
        harness.push(bad).unwrap();
        assert_eq!(board.active_at(Timestamp::from_secs(5)).len(), 1);

        // Plain UTF-8 fallback works and whitespace-only is ignored.
        let mut utf8_buf = harness.alloc(b"Plain UTF8");
        utf8_buf.pts = Timestamp::from_secs(7);
        utf8_buf.duration = Timestamp::from_secs(1);
        harness.push(utf8_buf).unwrap();
        assert_eq!(board.active_at(Timestamp::from_millis(7500))[0].text, "Plain UTF8");

        let mut blank = harness.alloc(b"   \n\t ");
        blank.pts = Timestamp::from_secs(8);
        blank.duration = Timestamp::from_secs(1);
        harness.push(blank).unwrap();
        assert!(board.active_at(Timestamp::from_millis(8500)).is_empty());

        // History retains earlier cues within 30s for LocalBack rewinds.
        assert_eq!(board.active_at(Timestamp::from_secs(2))[0].text, "Open");
    }

    #[test]
    fn cap_evicts_earliest_ending_cue_not_long_active_cue() {
        let board = CueBoard::new();
        // Long-running cue from 0s to 20s.
        board.push_raw(
            TRACK_DEFAULT,
            Timestamp::ZERO,
            Timestamp::from_secs(20),
            String::from("Long"),
        );
        for idx in 1..=(MAX_RETAINED_CUES_PER_TRACK + 5) as u64 {
            let start = Timestamp::from_millis(idx * 100);
            let end = Timestamp::from_millis(idx * 100 + 50);
            board.push_raw(TRACK_DEFAULT, start, end, format!("Short {idx}"));
        }
        let active = board.active_at(Timestamp::from_secs(15));
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].text, "Long");
    }

    #[test]
    fn multi_track_switches_instantly_without_losing_cues() {
        let board = CueBoard::new();
        board.push_raw(
            3,
            Timestamp::from_secs(1),
            Timestamp::from_secs(5),
            String::from("English"),
        );
        board.push_raw(4, Timestamp::from_secs(1), Timestamp::from_secs(5), String::from("Norsk"));

        board.set_active_track(Some(3));
        assert_eq!(board.active_track(), Some(3));
        assert_eq!(board.active_at(Timestamp::from_secs(2))[0].text, "English");

        board.set_active_track(Some(4));
        assert_eq!(board.active_track(), Some(4));
        assert_eq!(board.active_at(Timestamp::from_secs(2))[0].text, "Norsk");

        board.set_active_track(None);
        assert_eq!(board.active_track(), None);
        assert!(board.active_at(Timestamp::from_secs(2)).is_empty());
    }

    #[test]
    fn empty_clear_cue_closes_open_ended_cue_and_seek_keeps_active_open_cue() {
        let (sink, board) = CueSink::new();
        let mut harness = Harness::new(sink);
        harness.clock().advance(Timestamp::from_secs(10));
        harness.skip_to(Timestamp::from_secs(3)).unwrap();

        // Open-ended cue started at 1s (before seek point 3s) must NOT be dropped (SK-N7).
        let mut open = harness.alloc(&wire_text("Still visible"));
        open.pts = Timestamp::from_secs(1);
        open.duration = Timestamp::ZERO;
        harness.push(open).unwrap();
        assert_eq!(board.active_at(Timestamp::from_secs(3)).len(), 1);

        // Empty clear cue at 5s closes the preceding open-ended cue (SK-N7).
        let mut clear_cue = harness.alloc(b"");
        clear_cue.pts = Timestamp::from_secs(5);
        clear_cue.duration = Timestamp::ZERO;
        harness.push(clear_cue).unwrap();

        assert_eq!(board.active_at(Timestamp::from_secs(4)).len(), 1);
        assert!(board.active_at(Timestamp::from_secs(5)).is_empty());
    }
}
