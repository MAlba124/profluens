//! Coalesced seek and scrub state machine.
//! Ensures rapid timeline drags dispatch at most one in-flight seek at a time, preserves
//! snap modes across coalescing, recovers cleanly on dispatch failure, and tracks coarse
//! key-preview drags so release can finish with an accurate seek.

use profluens_core::pipeline::SeekMode;
use profluens_core::time::Timestamp;

use crate::skip::SeekSnap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrubState {
    Idle,
    Dispatching { target: Timestamp, snap: SeekSnap },
    InFlight { target: Timestamp, snap: SeekSnap, seek_gen: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekKind {
    Source,
    Smart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekDispatch {
    pub target: Timestamp,
    pub snap: SeekSnap,
    pub kind: SeekKind,
}

impl SeekDispatch {
    pub const fn mode(self) -> SeekMode {
        self.snap.to_core_mode()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScrubMachine {
    state: ScrubState,
    queued: Option<SeekDispatch>,
    pending_key_refine: Option<Timestamp>,
}

impl Default for ScrubMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrubMachine {
    pub const fn new() -> Self {
        Self { state: ScrubState::Idle, queued: None, pending_key_refine: None }
    }

    pub const fn state(&self) -> ScrubState {
        self.state
    }

    pub const fn is_busy(&self) -> bool {
        !matches!(self.state, ScrubState::Idle)
    }

    pub const fn queued(&self) -> Option<SeekDispatch> {
        self.queued
    }

    /// Requests a seek/scrub. Moves to `Dispatching` and returns `Some(SeekDispatch)` if ready
    /// to send immediately, or coalesces into `queued` if another seek is already active.
    pub fn request(
        &mut self,
        target: Timestamp,
        snap: SeekSnap,
        kind: SeekKind,
    ) -> Option<SeekDispatch> {
        let dispatch = SeekDispatch { target, snap, kind };
        match self.state {
            ScrubState::Idle => {
                self.queued = None;
                self.state = ScrubState::Dispatching { target, snap };
                self.update_refine(target, snap);
                Some(dispatch)
            }
            ScrubState::Dispatching { target: active_target, snap: active_snap }
            | ScrubState::InFlight { target: active_target, snap: active_snap, .. } => {
                if active_target == target && active_snap == snap {
                    self.queued = None;
                } else {
                    self.queued = Some(dispatch);
                }
                self.update_refine(target, snap);
                None
            }
        }
    }

    pub fn mark_dispatched(&mut self, dispatch: SeekDispatch, seek_gen: u64) {
        self.state =
            ScrubState::InFlight { target: dispatch.target, snap: dispatch.snap, seek_gen };
    }

    /// Completes a local/immediate seek that did not need to wait on a pipeline seek generation.
    pub fn mark_immediate_done(&mut self) {
        self.state = ScrubState::Idle;
    }

    /// Returns the machine to `Idle` after a failed dispatch without re-queuing the failed target
    /// so a later seek is never overwritten by a stale failure.
    pub fn on_dispatch_failed(&mut self) {
        self.state = ScrubState::Idle;
        self.queued = None;
    }

    /// Called when the pipeline settles at `completed_gen`.
    /// Returns the next coalesced seek (moving to `Dispatching`) if one arrived while in flight.
    pub fn on_settled(&mut self, completed_gen: u64) -> Option<SeekDispatch> {
        match self.state {
            ScrubState::Idle | ScrubState::Dispatching { .. } => None,
            ScrubState::InFlight { seek_gen, .. } => {
                if completed_gen < seek_gen {
                    return None;
                }
                if let Some(next) = self.queued.take() {
                    self.state = ScrubState::Dispatching { target: next.target, snap: next.snap };
                    Some(next)
                } else {
                    self.state = ScrubState::Idle;
                    None
                }
            }
        }
    }

    /// Called when a scrub drag finishes. If the drag's last seek was a coarse `KeyPreview`,
    /// returns `Some(target)` so the caller can issue a final `Accurate` seek and resume playback.
    pub fn finish_scrub(&mut self) -> Option<Timestamp> {
        self.pending_key_refine.take()
    }

    pub fn clear_queued(&mut self) {
        self.queued = None;
    }

    pub fn reset(&mut self) {
        self.state = ScrubState::Idle;
        self.queued = None;
        self.pending_key_refine = None;
    }

    fn update_refine(&mut self, target: Timestamp, snap: SeekSnap) {
        if snap == SeekSnap::KeyPreview {
            self.pending_key_refine = Some(target);
        } else {
            self.pending_key_refine = None;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn rapid_scrub_coalesces_to_latest_target_and_blocks_double_dispatch() {
        let mut scrub = ScrubMachine::new();
        let first = scrub.request(Timestamp::from_secs(10), SeekSnap::KeyPreview, SeekKind::Smart);
        assert_eq!(
            first,
            Some(SeekDispatch {
                target: Timestamp::from_secs(10),
                snap: SeekSnap::KeyPreview,
                kind: SeekKind::Smart,
            })
        );
        // Requesting again before mark_dispatched queues instead of double-dispatching.
        assert_eq!(
            scrub.request(Timestamp::from_secs(15), SeekSnap::KeyPreview, SeekKind::Smart),
            None
        );

        if let Some(dispatch) = first {
            scrub.mark_dispatched(dispatch, 1);
        }

        assert_eq!(
            scrub.request(Timestamp::from_secs(20), SeekSnap::KeyPreview, SeekKind::Smart),
            None
        );
        assert_eq!(
            scrub.request(Timestamp::from_secs(35), SeekSnap::Accurate, SeekKind::Source),
            None
        );
        assert_eq!(scrub.on_settled(0), None);

        let next = scrub.on_settled(1);
        assert_eq!(
            next,
            Some(SeekDispatch {
                target: Timestamp::from_secs(35),
                snap: SeekSnap::Accurate,
                kind: SeekKind::Source,
            })
        );
        assert_eq!(
            scrub.state(),
            ScrubState::Dispatching { target: Timestamp::from_secs(35), snap: SeekSnap::Accurate }
        );
        assert_eq!(scrub.queued(), None);
        scrub.mark_dispatched(next.unwrap(), 2);
        assert_eq!(scrub.on_settled(2), None);
        assert_eq!(scrub.state(), ScrubState::Idle);
    }

    #[test]
    fn dispatch_failure_does_not_replay_over_newer_seek_and_finish_scrub_refines() {
        let mut scrub = ScrubMachine::new();
        assert_eq!(scrub.on_settled(5), None);

        let first =
            scrub.request(Timestamp::from_secs(60), SeekSnap::KeyPreview, SeekKind::Smart).unwrap();
        scrub.on_dispatch_failed();
        assert_eq!(scrub.state(), ScrubState::Idle);
        assert_eq!(scrub.queued(), None);

        // Newer seek after failure must settle cleanly without replaying 60s (NF10).
        let second =
            scrub.request(Timestamp::from_secs(10), SeekSnap::Accurate, SeekKind::Smart).unwrap();
        scrub.mark_dispatched(second, 1);
        assert_eq!(scrub.on_settled(1), None);
        assert_eq!(scrub.state(), ScrubState::Idle);

        let preview = scrub.request(first.target, SeekSnap::KeyPreview, SeekKind::Smart).unwrap();
        scrub.mark_dispatched(preview, 2);
        assert_eq!(scrub.finish_scrub(), Some(Timestamp::from_secs(60)));
        assert_eq!(scrub.finish_scrub(), None);

        scrub.reset();
        assert_eq!(scrub.state(), ScrubState::Idle);
        assert_eq!(scrub.queued(), None);
    }

    #[test]
    fn duplicate_in_flight_seek_does_not_queue_redundant_replay() {
        let mut scrub = ScrubMachine::new();
        let first =
            scrub.request(Timestamp::from_secs(9), SeekSnap::Preview, SeekKind::Smart).unwrap();
        scrub.mark_dispatched(first, 1);

        // Identical target and snap while in flight must not re-run the seek on settle.
        assert_eq!(
            scrub.request(Timestamp::from_secs(9), SeekSnap::Preview, SeekKind::Smart),
            None
        );
        assert_eq!(scrub.queued(), None);
        assert_eq!(scrub.on_settled(1), None);
        assert_eq!(scrub.state(), ScrubState::Idle);

        // Moving to a new target then back to the active target cancels the queued detour.
        let second =
            scrub.request(Timestamp::from_secs(5), SeekSnap::Preview, SeekKind::Smart).unwrap();
        scrub.mark_dispatched(second, 2);
        assert_eq!(
            scrub.request(Timestamp::from_secs(12), SeekSnap::Preview, SeekKind::Smart),
            None
        );
        assert!(scrub.queued().is_some());
        assert_eq!(
            scrub.request(Timestamp::from_secs(5), SeekSnap::Preview, SeekKind::Smart),
            None
        );
        assert_eq!(scrub.queued(), None);
        assert_eq!(scrub.on_settled(2), None);
    }
}
