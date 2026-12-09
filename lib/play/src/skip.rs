//! Fine seeking and in-buffer skip planning for `PlaybackBuffer`.
//! Decides whether a seek/scrub can be satisfied instantly from retained RAM history
//! (backward rewind, forward keyframe cut, or forward scan-through) or requires a source seek.

use profluens_core::pipeline::SeekMode;
use profluens_core::time::Timestamp;
use profluens_core_elements::flow::BufferKeys;

use crate::rebuffer::RebufferMachine;

/// Fallback keyframe spacing (2 seconds) used before a stream's EWMA keyframe spacing is measured.
pub const DEFAULT_KEY_SPACING_NS: u64 = 2_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekSnap {
    Accurate,
    /// Accurate seek that presents the first decoded keyframe immediately while prerolling
    /// to target (`SeekMode::Preview` on source seeks).
    Preview,
    /// Snaps to the latest keyframe at or before target (maps to `SeekMode::Keyframe` on source
    /// seeks).
    SnapBefore,
    /// Snaps to a keyframe at or after target (degrades to `SeekMode::Accurate` on source seeks).
    SnapAfter,
    /// Snaps to the nearest keyframe (degrades to `SeekMode::Accurate` on source seeks).
    SnapNearest,
    KeyPreview,
}

impl SeekSnap {
    pub const fn to_core_mode(self) -> SeekMode {
        match self {
            SeekSnap::KeyPreview => SeekMode::Key,
            SeekSnap::SnapBefore => SeekMode::Keyframe,
            SeekSnap::Preview => SeekMode::Preview,
            SeekSnap::Accurate | SeekSnap::SnapAfter | SeekSnap::SnapNearest => SeekMode::Accurate,
        }
    }

    pub const fn is_exact(self) -> bool {
        matches!(self, SeekSnap::Accurate | SeekSnap::Preview)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipPlan {
    /// Target frame is already on screen while paused (still step).
    AlreadyShown { land_pts: Timestamp },
    /// Rewind inside `PlaybackBuffer` backward history from `cut_pts` keyframe, presenting at
    /// `land_pts`.
    LocalBack { cut_pts: Timestamp, land_pts: Timestamp },
    /// Jump forward inside `PlaybackBuffer` to `cut_pts` keyframe, presenting at `land_pts`.
    LocalCut { cut_pts: Timestamp, land_pts: Timestamp },
    /// Advance smoothly inside the current GOP without flushing the decoder.
    LocalThrough { land_pts: Timestamp },
    /// Target lies outside retained buffers and falls back to a full source seek.
    SourceSeek { target_pts: Timestamp, mode: SeekMode },
}

#[derive(Clone, Copy, Debug)]
pub struct SkipInput {
    pub position_pts: Timestamp,
    pub shown_pts: Timestamp,
    pub target_pts: Timestamp,
    pub frame_ns: u64,
    pub snap: SeekSnap,
    pub still: bool,
    pub has_video: bool,
    pub has_audio: bool,
    pub video_keys: BufferKeys,
    pub audio_keys: BufferKeys,
}

/// Returns true when a scrub gesture is within one keyframe interval of the displayed picture
/// and should automatically use fine (`Accurate`) seeking instead of coarse keyframe preview.
pub const fn should_scrub_exact(
    target_pts: Timestamp,
    shown_pts: Timestamp,
    key_spacing_ns: u64,
) -> bool {
    if target_pts.is_none() || shown_pts.is_none() {
        return false;
    }
    let apart = target_pts.0.abs_diff(shown_pts.0);
    let threshold = if key_spacing_ns > 0 { key_spacing_ns } else { DEFAULT_KEY_SPACING_NS };
    apart < threshold
}

/// Plans whether a seek can be executed zero-IO inside `PlaybackBuffer` or must seek the source.
pub fn plan_skip(input: &SkipInput, rebuffer: &RebufferMachine) -> SkipPlan {
    let fallback =
        SkipPlan::SourceSeek { target_pts: input.target_pts, mode: input.snap.to_core_mode() };
    if input.target_pts.is_none() || input.position_pts.is_none() {
        return fallback;
    }
    if input.snap == SeekSnap::KeyPreview {
        return fallback;
    }
    if (input.has_video && input.video_keys.snapshot.ended)
        || (input.has_audio && input.audio_keys.snapshot.ended)
    {
        return fallback;
    }

    if shown_past(input) {
        return plan_back(input, fallback);
    }

    if input.target_pts >= input.position_pts {
        return plan_ahead(input, rebuffer, fallback);
    }

    let near_shown = input.has_video
        && input.snap.is_exact()
        && input.frame_ns > 0
        && input.position_pts.saturating_sub(input.target_pts).0 < input.frame_ns / 2;
    if !near_shown {
        return plan_back(input, fallback);
    }

    if input.still {
        let on_screen = input.shown_pts.is_some()
            && input.target_pts >= input.shown_pts
            && input.target_pts.saturating_sub(input.shown_pts).0 < input.frame_ns;
        return if on_screen {
            SkipPlan::AlreadyShown { land_pts: input.position_pts }
        } else {
            plan_back(input, fallback)
        };
    }

    plan_back(input, fallback)
}

fn shown_past(input: &SkipInput) -> bool {
    input.has_video
        && input.snap.is_exact()
        && input.shown_pts.is_some()
        && input.target_pts > input.position_pts
        && input.target_pts <= input.shown_pts
}

fn audio_covers(input: &SkipInput, land_pts: Timestamp) -> bool {
    if !input.has_audio {
        return true;
    }
    let snap = input.audio_keys.snapshot;
    if snap.ended {
        return false;
    }
    let first = if snap.kept_first_pts.is_some() { snap.kept_first_pts } else { snap.read_pts };
    first.is_some()
        && first <= land_pts
        && (snap.eos || (snap.buffered_end_pts.is_some() && snap.buffered_end_pts >= land_pts))
}

fn best_key_by(keys: &BufferKeys, target_pts: Timestamp) -> Timestamp {
    let kept =
        (keys.kept_by_pts.is_some() && keys.kept_by_pts <= target_pts).then_some(keys.kept_by_pts);
    let ahead = (keys.ahead_by_pts.is_some() && keys.ahead_by_pts <= target_pts)
        .then_some(keys.ahead_by_pts);
    match (kept, ahead) {
        (Some(lhs), Some(rhs)) => lhs.max(rhs),
        (Some(val), None) | (None, Some(val)) => val,
        (None, None) => Timestamp::NONE,
    }
}

fn best_key_past(keys: &BufferKeys, target_pts: Timestamp) -> Timestamp {
    let kept = (keys.kept_past_pts.is_some() && keys.kept_past_pts > target_pts)
        .then_some(keys.kept_past_pts);
    let ahead = (keys.ahead_past_pts.is_some() && keys.ahead_past_pts > target_pts)
        .then_some(keys.ahead_past_pts);
    match (kept, ahead) {
        (Some(lhs), Some(rhs)) => lhs.min(rhs),
        (Some(val), None) | (None, Some(val)) => val,
        (None, None) => Timestamp::NONE,
    }
}

fn plan_back(input: &SkipInput, fallback: SkipPlan) -> SkipPlan {
    if !input.has_video {
        if !input.has_audio {
            return fallback;
        }
        let audio_by = input.audio_keys.kept_by_pts;
        if audio_by.is_none() || !audio_covers(input, input.target_pts) {
            return fallback;
        }
        return SkipPlan::LocalBack { cut_pts: audio_by, land_pts: input.target_pts };
    }

    let kept_by = input.video_keys.kept_by_pts;
    if kept_by.is_none() {
        return fallback;
    }
    let past = best_key_past(&input.video_keys, input.target_pts);

    let (cut_pts, land_pts) = match input.snap {
        SeekSnap::Accurate | SeekSnap::Preview => (kept_by, input.target_pts),
        SeekSnap::SnapBefore => (kept_by, kept_by),
        SeekSnap::SnapAfter => {
            if kept_by == input.target_pts {
                (kept_by, kept_by)
            } else if past.is_some() && past <= input.position_pts {
                (past, past)
            } else {
                return fallback;
            }
        }
        SeekSnap::SnapNearest => {
            if kept_by == input.target_pts {
                (kept_by, kept_by)
            } else if past.is_some() && past <= input.position_pts {
                let dist_by = input.target_pts.saturating_sub(kept_by).0;
                let dist_past = past.saturating_sub(input.target_pts).0;
                if dist_by <= dist_past { (kept_by, kept_by) } else { (past, past) }
            } else {
                (kept_by, kept_by)
            }
        }
        SeekSnap::KeyPreview => return fallback,
    };

    if !audio_covers(input, land_pts) {
        return fallback;
    }
    SkipPlan::LocalBack { cut_pts, land_pts }
}

fn plan_ahead(input: &SkipInput, rebuffer: &RebufferMachine, fallback: SkipPlan) -> SkipPlan {
    let (plan, land_pts) = if !input.has_video {
        if !input.audio_keys.ahead_reached && !input.audio_keys.snapshot.eos {
            return fallback;
        }
        (SkipPlan::LocalThrough { land_pts: input.target_pts }, input.target_pts)
    } else {
        let keys = &input.video_keys;
        match input.snap {
            SeekSnap::Accurate | SeekSnap::Preview => {
                if !keys.ahead_reached && !keys.snapshot.eos {
                    return fallback;
                }
                if keys.ahead_by_pts.is_some() {
                    (
                        SkipPlan::LocalCut {
                            cut_pts: keys.ahead_by_pts,
                            land_pts: input.target_pts,
                        },
                        input.target_pts,
                    )
                } else {
                    (SkipPlan::LocalThrough { land_pts: input.target_pts }, input.target_pts)
                }
            }
            SeekSnap::SnapBefore | SeekSnap::SnapAfter | SeekSnap::SnapNearest => {
                let snapped = snap_merged_key(input.snap, input.target_pts, keys);
                if snapped.is_none() {
                    return fallback;
                }
                let in_back_region = (keys.kept_by_pts.is_some() && snapped == keys.kept_by_pts)
                    || (keys.kept_past_pts.is_some() && snapped == keys.kept_past_pts);
                let chosen = if in_back_region {
                    SkipPlan::LocalBack { cut_pts: snapped, land_pts: snapped }
                } else {
                    SkipPlan::LocalCut { cut_pts: snapped, land_pts: snapped }
                };
                (chosen, snapped)
            }
            SeekSnap::KeyPreview => return fallback,
        }
    };

    let buffered_end = if input.has_video {
        input.video_keys.snapshot.buffered_end_pts
    } else {
        input.audio_keys.snapshot.buffered_end_pts
    };
    let is_eos =
        if input.has_video { input.video_keys.snapshot.eos } else { input.audio_keys.snapshot.eos };

    let has_headroom = input.still
        || is_eos
        || land_pts <= input.position_pts
        || (buffered_end.is_some()
            && rebuffer.can_skip_in_buffer(
                input.position_pts.0 / 1_000_000,
                land_pts.0 / 1_000_000,
                buffered_end.0 / 1_000_000,
            ));

    if has_headroom && audio_covers(input, land_pts) { plan } else { fallback }
}

fn snap_merged_key(snap: SeekSnap, target_pts: Timestamp, keys: &BufferKeys) -> Timestamp {
    let by = best_key_by(keys, target_pts);
    let past = best_key_past(keys, target_pts);
    match snap {
        SeekSnap::SnapAfter => {
            if by == target_pts {
                by
            } else {
                past
            }
        }
        SeekSnap::SnapBefore => {
            if keys.ahead_reached || keys.snapshot.eos || by == target_pts {
                by
            } else {
                Timestamp::NONE
            }
        }
        SeekSnap::SnapNearest => {
            if by == target_pts {
                return by;
            }
            if by.is_none() || past.is_none() {
                return Timestamp::NONE;
            }
            let dist_by = target_pts.saturating_sub(by).0;
            let dist_past = past.saturating_sub(target_pts).0;
            if dist_by <= dist_past { by } else { past }
        }
        SeekSnap::Accurate | SeekSnap::Preview | SeekSnap::KeyPreview => Timestamp::NONE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rebuffer::RebufferConfig;
    use profluens_core_elements::flow::BufferSnapshot;

    fn sample_input() -> SkipInput {
        let video_snap = BufferSnapshot {
            kept_first_pts: Timestamp::from_secs(0),
            read_pts: Timestamp::from_secs(10),
            buffered_end_pts: Timestamp::from_secs(20),
            back_bytes: 4 << 20,
            ahead_bytes: 4 << 20,
            back_ns: 10_000_000_000,
            ahead_ns: 10_000_000_000,
            key_spacing_ns: 2_000_000_000,
            eos: false,
            ended: false,
            ahead_full: false,
        };
        let audio_snap = BufferSnapshot {
            kept_first_pts: Timestamp::from_secs(0),
            read_pts: Timestamp::from_secs(10),
            buffered_end_pts: Timestamp::from_secs(20),
            back_bytes: 512 << 10,
            ahead_bytes: 512 << 10,
            back_ns: 10_000_000_000,
            ahead_ns: 10_000_000_000,
            key_spacing_ns: 20_000_000,
            eos: false,
            ended: false,
            ahead_full: false,
        };
        SkipInput {
            position_pts: Timestamp::from_secs(10),
            shown_pts: Timestamp::from_secs(10),
            target_pts: Timestamp::from_secs(5),
            frame_ns: 33_333_333,
            snap: SeekSnap::Accurate,
            still: false,
            has_video: true,
            has_audio: true,
            video_keys: BufferKeys {
                snapshot: video_snap,
                kept_by_pts: Timestamp::from_secs(4),
                kept_past_pts: Timestamp::from_secs(6),
                ahead_by_pts: Timestamp::from_secs(14),
                ahead_past_pts: Timestamp::from_secs(16),
                ahead_reached: true,
            },
            audio_keys: BufferKeys {
                snapshot: audio_snap,
                kept_by_pts: Timestamp::from_secs(5),
                kept_past_pts: Timestamp::from_secs(6),
                ahead_by_pts: Timestamp::from_secs(15),
                ahead_past_pts: Timestamp::from_secs(16),
                ahead_reached: true,
            },
        }
    }

    #[test]
    fn plans_backward_ram_rewind_when_keyframe_and_audio_retained() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());
        let input = sample_input();
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(4),
                land_pts: Timestamp::from_secs(5),
            }
        );
    }

    #[test]
    fn plans_forward_keyframe_cut_and_snap_nearest_tie_breaker() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());
        let mut input = sample_input();
        input.target_pts = Timestamp::from_secs(15);
        input.snap = SeekSnap::Accurate;
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalCut {
                cut_pts: Timestamp::from_secs(14),
                land_pts: Timestamp::from_secs(15),
            }
        );

        input.snap = SeekSnap::SnapNearest;
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalCut {
                cut_pts: Timestamp::from_secs(14),
                land_pts: Timestamp::from_secs(14),
            }
        );
    }

    #[test]
    fn snap_after_exact_keyframe_hit_lands_on_that_keyframe() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());
        let mut input = sample_input();
        // Backward exact hit at 4s.
        input.target_pts = Timestamp::from_secs(4);
        input.snap = SeekSnap::SnapAfter;
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(4),
                land_pts: Timestamp::from_secs(4),
            }
        );
        // Forward exact hit at 14s.
        input.target_pts = Timestamp::from_secs(14);
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalCut {
                cut_pts: Timestamp::from_secs(14),
                land_pts: Timestamp::from_secs(14),
            }
        );
    }

    #[test]
    fn forward_snap_uses_already_emitted_backward_keys() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());
        let mut input = sample_input();
        // Position at 8s, read cursor already at 10s, target at 9s with keyframe at 8s (in
        // kept_by).
        input.position_pts = Timestamp::from_secs(8);
        input.shown_pts = Timestamp::from_secs(8);
        input.target_pts = Timestamp::from_secs(9);
        input.video_keys.kept_by_pts = Timestamp::from_secs(8);
        input.video_keys.kept_past_pts = Timestamp::from_secs(10);
        input.video_keys.ahead_by_pts = Timestamp::NONE;
        input.video_keys.ahead_past_pts = Timestamp::from_secs(12);
        input.snap = SeekSnap::SnapBefore;

        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(8),
                land_pts: Timestamp::from_secs(8),
            }
        );
    }

    #[test]
    fn already_shown_shown_past_and_paused_audio_retention_work_correctly() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());

        // Paused target within same frame duration returns AlreadyShown.
        let mut still_hit = sample_input();
        still_hit.still = true;
        still_hit.position_pts = Timestamp::from_millis(10_010);
        still_hit.shown_pts = Timestamp::from_millis(10_000);
        still_hit.target_pts = Timestamp::from_millis(10_005);
        assert_eq!(
            plan_skip(&still_hit, &rebuffer),
            SkipPlan::AlreadyShown { land_pts: Timestamp::from_millis(10_010) }
        );

        // shown_past triggers LocalBack even though target > position.
        let mut past_in = sample_input();
        past_in.position_pts = Timestamp::from_secs(8);
        past_in.shown_pts = Timestamp::from_secs(10);
        past_in.target_pts = Timestamp::from_secs(9);
        assert_eq!(
            plan_skip(&past_in, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(4),
                land_pts: Timestamp::from_secs(9),
            }
        );

        // Paused video seek still checks audio retention (no desync on resume).
        let mut paused_uncovered = sample_input();
        paused_uncovered.still = true;
        paused_uncovered.audio_keys.snapshot.kept_first_pts = Timestamp::from_secs(7);
        assert_eq!(
            plan_skip(&paused_uncovered, &rebuffer),
            SkipPlan::SourceSeek { target_pts: Timestamp::from_secs(5), mode: SeekMode::Accurate }
        );
    }

    #[test]
    fn audio_only_paused_rewind_ended_buffer_and_snap_before_fallback() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());

        // Audio-only rewind works even when paused (still = true).
        let mut audio_only = sample_input();
        audio_only.has_video = false;
        audio_only.still = true;
        audio_only.target_pts = Timestamp::from_secs(5);
        assert_eq!(
            plan_skip(&audio_only, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(5),
                land_pts: Timestamp::from_secs(5),
            }
        );

        // Ended PlaybackBuffer forces SourceSeek (P3).
        let mut ended = sample_input();
        ended.video_keys.snapshot.ended = true;
        ended.snap = SeekSnap::SnapBefore;
        assert_eq!(
            plan_skip(&ended, &rebuffer),
            SkipPlan::SourceSeek { target_pts: Timestamp::from_secs(5), mode: SeekMode::Keyframe }
        );

        // KeyPreview and NONE target/position fall back to SourceSeek.
        let mut preview = sample_input();
        preview.snap = SeekSnap::KeyPreview;
        assert_eq!(
            plan_skip(&preview, &rebuffer),
            SkipPlan::SourceSeek { target_pts: Timestamp::from_secs(5), mode: SeekMode::Key }
        );

        let mut none_target = sample_input();
        none_target.target_pts = Timestamp::NONE;
        assert_eq!(
            plan_skip(&none_target, &rebuffer),
            SkipPlan::SourceSeek { target_pts: Timestamp::NONE, mode: SeekMode::Accurate }
        );
    }

    #[test]
    fn headroom_failure_eos_ahead_and_video_only_paths() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());

        // Insufficient forward headroom (< 250ms before buffered_end) falls back.
        let mut tight = sample_input();
        tight.target_pts = Timestamp::from_millis(19_900);
        tight.video_keys.ahead_by_pts = Timestamp::NONE;
        assert_eq!(
            plan_skip(&tight, &rebuffer),
            SkipPlan::SourceSeek {
                target_pts: Timestamp::from_millis(19_900),
                mode: SeekMode::Accurate,
            }
        );

        // With EOS (not yet ended), headroom check passes.
        tight.video_keys.snapshot.eos = true;
        tight.has_audio = false;
        assert_eq!(
            plan_skip(&tight, &rebuffer),
            SkipPlan::LocalThrough { land_pts: Timestamp::from_millis(19_900) }
        );
    }

    #[test]
    fn scrub_exact_switches_below_keyframe_spacing() {
        let shown = Timestamp::from_secs(10);
        assert!(should_scrub_exact(Timestamp::from_millis(11_500), shown, 2_000_000_000));
        assert!(!should_scrub_exact(Timestamp::from_millis(12_500), shown, 2_000_000_000));
        assert!(should_scrub_exact(Timestamp::from_millis(9_000), shown, 0));
    }

    #[test]
    fn snap_before_with_audio_checks_audio_retention_at_land_keyframe() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());
        let mut input = sample_input();
        input.target_pts = Timestamp::from_secs(9);
        input.snap = SeekSnap::SnapBefore;
        input.video_keys.kept_by_pts = Timestamp::from_secs(8);
        // Video key at 8s, audio kept_first is 8.5s (covers 9s target, does NOT cover 8s land!).
        input.audio_keys.snapshot.kept_first_pts = Timestamp::from_millis(8500);
        input.audio_keys.kept_by_pts = Timestamp::from_millis(8500);
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::SourceSeek { target_pts: Timestamp::from_secs(9), mode: SeekMode::Keyframe }
        );

        // Once audio covers 8s land keyframe, LocalBack lands cleanly on 8s (SK-S3).
        input.audio_keys.snapshot.kept_first_pts = Timestamp::from_secs(8);
        input.audio_keys.kept_by_pts = Timestamp::from_secs(8);
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(8),
                land_pts: Timestamp::from_secs(8),
            }
        );
    }

    #[test]
    fn preview_snap_uses_ram_skips_and_falls_back_to_preview_source_seek() {
        let rebuffer = RebufferMachine::new(RebufferConfig::default());
        let mut input = sample_input();
        input.snap = SeekSnap::Preview;

        // In-RAM backward rewind stays LocalBack.
        input.target_pts = Timestamp::from_secs(5);
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalBack {
                cut_pts: Timestamp::from_secs(4),
                land_pts: Timestamp::from_secs(5),
            }
        );

        // In-GOP forward skip stays LocalThrough without flush.
        input.target_pts = Timestamp::from_secs(12);
        input.video_keys.ahead_by_pts = Timestamp::NONE;
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::LocalThrough { land_pts: Timestamp::from_secs(12) }
        );

        // Out-of-buffer target falls back to SeekMode::Preview.
        input.target_pts = Timestamp::from_secs(45);
        input.video_keys.ahead_reached = false;
        assert_eq!(
            plan_skip(&input, &rebuffer),
            SkipPlan::SourceSeek {
                target_pts: Timestamp::from_secs(45),
                mode: SeekMode::Preview,
            }
        );
    }
}
