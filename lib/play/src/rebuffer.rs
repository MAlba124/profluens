//! Network rebuffer hysteresis and forward skip headroom state machine.

use std::fmt;

const DEFAULT_START_DEFAULT_MS: u64 = 1000;
const DEFAULT_START_FAST_MS: u64 = 250;
const DEFAULT_RECOVERY_MS: u64 = 2000;
const DEFAULT_FAST_RATE_MULTIPLIER: u64 = 3;
const DEFAULT_STALL_FLOOR_MS: u64 = 40;
const DEFAULT_SKIP_HEADROOM_MS: u64 = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebufferConfigError {
    InvalidFastMultiplier,
    InvalidThresholdOrder,
}

impl fmt::Display for RebufferConfigError {
    fn fmt(&self, fmt_out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RebufferConfigError::InvalidFastMultiplier => {
                fmt_out.write_str("fast_rate_multiplier must be greater than zero")
            }
            RebufferConfigError::InvalidThresholdOrder => fmt_out.write_str(
                "rebuffer thresholds must satisfy stall_floor_ms < start_fast_ms <= start_default_ms <= recovery_ms",
            ),
        }
    }
}

impl std::error::Error for RebufferConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebufferState {
    Starting,
    Playing,
    Stalled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebufferAction {
    Hold,
    PauseForBuffer,
    ResumePlayback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RebufferConfig {
    pub start_default_ms: u64,
    pub start_fast_ms: u64,
    pub recovery_ms: u64,
    pub fast_rate_multiplier: u64,
    pub stall_floor_ms: u64,
    pub skip_headroom_ms: u64,
}

impl Default for RebufferConfig {
    fn default() -> Self {
        Self {
            start_default_ms: DEFAULT_START_DEFAULT_MS,
            start_fast_ms: DEFAULT_START_FAST_MS,
            recovery_ms: DEFAULT_RECOVERY_MS,
            fast_rate_multiplier: DEFAULT_FAST_RATE_MULTIPLIER,
            stall_floor_ms: DEFAULT_STALL_FLOOR_MS,
            skip_headroom_ms: DEFAULT_SKIP_HEADROOM_MS,
        }
    }
}

impl RebufferConfig {
    pub const fn validate(&self) -> Result<(), RebufferConfigError> {
        if self.fast_rate_multiplier == 0 {
            return Err(RebufferConfigError::InvalidFastMultiplier);
        }
        if !(self.stall_floor_ms < self.start_fast_ms
            && self.start_fast_ms <= self.start_default_ms
            && self.start_default_ms <= self.recovery_ms)
        {
            return Err(RebufferConfigError::InvalidThresholdOrder);
        }
        Ok(())
    }

    /// Clamps thresholds so recovery cannot exceed the buffer's configured ahead capacity and
    /// preserves strict threshold ordering even when `max_ahead_ms` is large (SK-S19).
    pub const fn clamped_for_buffer_ms(self, max_ahead_ms: u64) -> Self {
        let recovery_ms = if max_ahead_ms > 0 && self.recovery_ms > max_ahead_ms {
            max_ahead_ms
        } else {
            self.recovery_ms
        };
        let start_default_ms =
            if self.start_default_ms > recovery_ms { recovery_ms } else { self.start_default_ms };
        let start_fast_ms = if self.start_fast_ms > start_default_ms {
            start_default_ms
        } else {
            self.start_fast_ms
        };
        let stall_floor_ms = if self.stall_floor_ms >= start_fast_ms {
            start_fast_ms.saturating_sub(1)
        } else {
            self.stall_floor_ms
        };
        Self { start_default_ms, start_fast_ms, recovery_ms, stall_floor_ms, ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferSample {
    pub buffered_ms: u64,
    /// Download/fill speed in milli-multiples of realtime playback (1000 = 1.0x, 3000 = 3.0x).
    pub fill_rate_milli: u64,
    pub source_eos: bool,
    pub user_paused: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct RebufferMachine {
    config: RebufferConfig,
    state: RebufferState,
}

impl RebufferMachine {
    pub const fn new(config: RebufferConfig) -> Self {
        Self { config, state: RebufferState::Starting }
    }

    pub const fn config(&self) -> RebufferConfig {
        self.config
    }

    pub const fn state(&self) -> RebufferState {
        self.state
    }

    pub fn reset_for_seek(&mut self) {
        self.state = RebufferState::Starting;
    }

    pub fn step(&mut self, sample: BufferSample) -> RebufferAction {
        if sample.user_paused {
            return RebufferAction::Hold;
        }
        match self.state {
            RebufferState::Starting => {
                if sample.source_eos || sample.buffered_ms >= self.start_target_ms(sample) {
                    self.state = RebufferState::Playing;
                    RebufferAction::ResumePlayback
                } else {
                    RebufferAction::Hold
                }
            }
            RebufferState::Playing => {
                if !sample.source_eos && sample.buffered_ms <= self.config.stall_floor_ms {
                    self.state = RebufferState::Stalled;
                    RebufferAction::PauseForBuffer
                } else {
                    RebufferAction::Hold
                }
            }
            RebufferState::Stalled => {
                if sample.source_eos || sample.buffered_ms >= self.config.recovery_ms {
                    self.state = RebufferState::Playing;
                    RebufferAction::ResumePlayback
                } else {
                    RebufferAction::Hold
                }
            }
        }
    }

    /// Returns true if jumping from `current_ms` to `target_ms` stays inside the
    /// already buffered forward window without requiring a flushing seek.
    pub const fn can_skip_in_buffer(
        &self,
        current_ms: u64,
        target_ms: u64,
        buffered_until_ms: u64,
    ) -> bool {
        if target_ms < current_ms {
            return false;
        }
        let needed = target_ms.saturating_add(self.config.skip_headroom_ms);
        buffered_until_ms >= needed
    }

    const fn start_target_ms(&self, sample: BufferSample) -> u64 {
        let fast_threshold = self.config.fast_rate_multiplier.saturating_mul(1000);
        if sample.fill_rate_milli >= fast_threshold {
            self.config.start_fast_ms
        } else {
            self.config.start_default_ms
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_start_triggers_at_fast_fill_rate_and_exact_boundary() {
        let mut machine = RebufferMachine::new(RebufferConfig::default());
        assert_eq!(machine.state(), RebufferState::Starting);

        let slow_action = machine.step(BufferSample {
            buffered_ms: 300,
            fill_rate_milli: 2999,
            source_eos: false,
            user_paused: false,
        });
        assert_eq!(slow_action, RebufferAction::Hold);

        let fast_action = machine.step(BufferSample {
            buffered_ms: 250,
            fill_rate_milli: 3000,
            source_eos: false,
            user_paused: false,
        });
        assert_eq!(fast_action, RebufferAction::ResumePlayback);
        assert_eq!(machine.state(), RebufferState::Playing);
    }

    #[test]
    fn stall_and_hysteresis_recovery_with_exact_boundaries() {
        let mut machine = RebufferMachine::new(RebufferConfig::default());
        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 1000,
                fill_rate_milli: 1000,
                source_eos: false,
                user_paused: false,
            }),
            RebufferAction::ResumePlayback
        );

        // Exactly at stall_floor_ms (40ms) stalls, while EOS does not stall.
        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 0,
                fill_rate_milli: 0,
                source_eos: true,
                user_paused: false,
            }),
            RebufferAction::Hold
        );
        assert_eq!(machine.state(), RebufferState::Playing);

        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 40,
                fill_rate_milli: 500,
                source_eos: false,
                user_paused: false,
            }),
            RebufferAction::PauseForBuffer
        );
        assert_eq!(machine.state(), RebufferState::Stalled);

        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 1999,
                fill_rate_milli: 4000,
                source_eos: false,
                user_paused: false,
            }),
            RebufferAction::Hold
        );
        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 2000,
                fill_rate_milli: 2000,
                source_eos: false,
                user_paused: false,
            }),
            RebufferAction::ResumePlayback
        );
        assert_eq!(machine.state(), RebufferState::Playing);
    }

    #[test]
    fn user_paused_holds_in_every_state_and_reset_recovers_from_stalled() {
        let mut machine = RebufferMachine::new(RebufferConfig::default());
        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 5000,
                fill_rate_milli: 5000,
                source_eos: false,
                user_paused: true,
            }),
            RebufferAction::Hold
        );
        assert_eq!(machine.state(), RebufferState::Starting);

        let _ = machine.step(BufferSample {
            buffered_ms: 1500,
            fill_rate_milli: 1000,
            source_eos: false,
            user_paused: false,
        });
        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 0,
                fill_rate_milli: 0,
                source_eos: false,
                user_paused: true,
            }),
            RebufferAction::Hold
        );
        assert_eq!(machine.state(), RebufferState::Playing);

        let _ = machine.step(BufferSample {
            buffered_ms: 10,
            fill_rate_milli: 0,
            source_eos: false,
            user_paused: false,
        });
        assert_eq!(machine.state(), RebufferState::Stalled);
        assert_eq!(
            machine.step(BufferSample {
                buffered_ms: 5000,
                fill_rate_milli: 5000,
                source_eos: false,
                user_paused: true,
            }),
            RebufferAction::Hold
        );
        machine.reset_for_seek();
        assert_eq!(machine.state(), RebufferState::Starting);
    }

    #[test]
    fn config_validation_clamping_and_saturating_headroom() {
        assert_eq!(RebufferConfig::default().validate(), Ok(()));

        let bad_order = RebufferConfig { recovery_ms: 30, ..RebufferConfig::default() };
        assert_eq!(bad_order.validate(), Err(RebufferConfigError::InvalidThresholdOrder));

        let zero_mult = RebufferConfig { fast_rate_multiplier: 0, ..RebufferConfig::default() };
        assert_eq!(zero_mult.validate(), Err(RebufferConfigError::InvalidFastMultiplier));

        let clamped = RebufferConfig::default().clamped_for_buffer_ms(500);
        assert_eq!(clamped.recovery_ms, 500);
        assert_eq!(clamped.start_default_ms, 500);
        assert_eq!(clamped.validate(), Ok(()));

        let machine = RebufferMachine::new(RebufferConfig::default());
        assert!(machine.can_skip_in_buffer(10_000, 12_000, 12_250));
        assert!(!machine.can_skip_in_buffer(10_000, 12_000, 12_249));
        assert!(machine.can_skip_in_buffer(u64::MAX - 10, u64::MAX, u64::MAX));
    }
}
