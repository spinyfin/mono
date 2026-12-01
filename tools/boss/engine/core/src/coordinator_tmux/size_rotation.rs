//! Policy gate for `coordinator_size_rotation` (R8 step 2).
//!
//! When the live coordinator's observed main-session context passes
//! [`COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS`], the engine rotates it to a
//! fresh session through the existing handoff flow. This module holds the pure
//! eligibility and cooldown logic so tests can drive it deterministically with
//! fake context readings and timestamps without sleeping.

use std::time::Duration;

use boss_protocol::CoordinatorBackend;

/// Main-session context threshold (in tokens) above which
/// `coordinator_size_rotation` triggers a handoff rotation.
pub const COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS: i64 = 150_000;

/// Minimum interval between completed automatic context-size rotations so a
/// pathological session cannot rotate in a loop.
pub const COORDINATOR_SIZE_ROTATION_MIN_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Shorter cooldown after a failed rotation attempt (for example, inbox
/// delivery timed out because the coordinator was mid-turn) so the engine does
/// not hammer the inbox every supervisor tick while still retrying once the
/// turn settles.
pub const COORDINATOR_SIZE_ROTATION_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// Why the size-rotation gate did (or did not) allow a rotation right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeRotationDecision {
    /// Rotate the live session through the handoff flow.
    Rotate {
        observed_context_tokens: i64,
        threshold_tokens: i64,
    },
    /// The coordinator is not running on the terminal backend.
    UnsupportedBackend,
    /// Either the live session did not launch under `coordinator_size_rotation`
    /// or the live experiment flag is currently off / held in its lane.
    ExperimentInactive,
    /// No observed main-session context reading matches the live spawn token.
    NoContextReading,
    /// Observed context has not passed the threshold.
    BelowThreshold {
        observed_context_tokens: i64,
        threshold_tokens: i64,
    },
    /// A rotation completed within `min_interval`.
    WithinMinInterval { remaining_secs: i64 },
    /// A recent rotation attempt failed within `failure_backoff`.
    WithinFailureBackoff { remaining_secs: i64 },
}

/// Inputs inspected by [`CoordinatorSizeRotationGate::evaluate`].
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct SizeRotationInput<'a> {
    pub backend: CoordinatorBackend,
    pub live_spawn_token: &'a str,
    /// Whether the live session's launch-time `experiment_arms` enrolled it in
    /// `coordinator_size_rotation`.
    pub session_enrolled: bool,
    /// Whether live feature flags currently have `coordinator_size_rotation`
    /// running (kill switch + lane guard).
    pub flag_active: bool,
    /// Latest observed main-session context reading for `live_spawn_token`, if
    /// available.
    pub observed_context_tokens: Option<i64>,
    /// Current wall-clock time (Unix epoch seconds).
    pub now_epoch_s: i64,
}

/// Cooldown and threshold state for automatic coordinator context-size
/// rotation. Owned by the engine's `ServerState`.
#[derive(Debug, Clone)]
pub struct CoordinatorSizeRotationGate {
    threshold_tokens: i64,
    min_interval_secs: i64,
    failure_backoff_secs: i64,
    last_rotated_at_epoch_s: Option<i64>,
    last_failure_at_epoch_s: Option<i64>,
}

impl Default for CoordinatorSizeRotationGate {
    fn default() -> Self {
        Self::new(
            COORDINATOR_SIZE_ROTATION_THRESHOLD_TOKENS,
            COORDINATOR_SIZE_ROTATION_MIN_INTERVAL,
            COORDINATOR_SIZE_ROTATION_FAILURE_BACKOFF,
        )
    }
}

impl CoordinatorSizeRotationGate {
    pub fn new(threshold_tokens: i64, min_interval: Duration, failure_backoff: Duration) -> Self {
        Self {
            threshold_tokens,
            min_interval_secs: i64::try_from(min_interval.as_secs()).unwrap_or(i64::MAX),
            failure_backoff_secs: i64::try_from(failure_backoff.as_secs()).unwrap_or(i64::MAX),
            last_rotated_at_epoch_s: None,
            last_failure_at_epoch_s: None,
        }
    }

    pub fn threshold_tokens(&self) -> i64 {
        self.threshold_tokens
    }

    /// Pure decision: whether the live coordinator should be rotated right now.
    pub fn evaluate(&self, input: SizeRotationInput<'_>) -> SizeRotationDecision {
        if input.backend != CoordinatorBackend::Terminal {
            return SizeRotationDecision::UnsupportedBackend;
        }
        if !input.session_enrolled || !input.flag_active {
            return SizeRotationDecision::ExperimentInactive;
        }
        if input.live_spawn_token.is_empty() {
            return SizeRotationDecision::NoContextReading;
        }
        let Some(observed) = input.observed_context_tokens else {
            return SizeRotationDecision::NoContextReading;
        };
        if observed <= self.threshold_tokens {
            return SizeRotationDecision::BelowThreshold {
                observed_context_tokens: observed,
                threshold_tokens: self.threshold_tokens,
            };
        }
        if let Some(last) = self.last_rotated_at_epoch_s {
            let elapsed = input.now_epoch_s.saturating_sub(last);
            if elapsed < self.min_interval_secs {
                return SizeRotationDecision::WithinMinInterval {
                    remaining_secs: self.min_interval_secs - elapsed,
                };
            }
        }
        if let Some(last) = self.last_failure_at_epoch_s {
            let elapsed = input.now_epoch_s.saturating_sub(last);
            if elapsed < self.failure_backoff_secs {
                return SizeRotationDecision::WithinFailureBackoff {
                    remaining_secs: self.failure_backoff_secs - elapsed,
                };
            }
        }
        SizeRotationDecision::Rotate {
            observed_context_tokens: observed,
            threshold_tokens: self.threshold_tokens,
        }
    }

    /// Record a completed automatic rotation at `now_epoch_s`. Clears any prior
    /// failure backoff.
    pub fn record_rotated(&mut self, now_epoch_s: i64) {
        self.last_rotated_at_epoch_s = Some(now_epoch_s);
        self.last_failure_at_epoch_s = None;
    }

    /// Record a failed rotation attempt at `now_epoch_s` (session left alive).
    pub fn record_failure(&mut self, now_epoch_s: i64) {
        self.last_failure_at_epoch_s = Some(now_epoch_s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(observed: Option<i64>, now: i64) -> SizeRotationInput<'static> {
        SizeRotationInput {
            backend: CoordinatorBackend::Terminal,
            live_spawn_token: "tok-1",
            session_enrolled: true,
            flag_active: true,
            observed_context_tokens: observed,
            now_epoch_s: now,
        }
    }

    #[test]
    fn triggers_only_when_observed_context_strictly_passes_150k() {
        let gate = CoordinatorSizeRotationGate::default();
        assert_eq!(
            gate.evaluate(input(None, 1_000)),
            SizeRotationDecision::NoContextReading
        );
        assert_eq!(
            gate.evaluate(input(Some(150_000), 1_000)),
            SizeRotationDecision::BelowThreshold {
                observed_context_tokens: 150_000,
                threshold_tokens: 150_000,
            }
        );
        assert_eq!(
            gate.evaluate(input(Some(150_001), 1_000)),
            SizeRotationDecision::Rotate {
                observed_context_tokens: 150_001,
                threshold_tokens: 150_000,
            }
        );
    }

    #[test]
    fn enforces_minimum_interval_between_rotations() {
        let mut gate = CoordinatorSizeRotationGate::default();
        assert_eq!(
            gate.evaluate(input(Some(180_000), 1_000)),
            SizeRotationDecision::Rotate {
                observed_context_tokens: 180_000,
                threshold_tokens: 150_000,
            }
        );
        gate.record_rotated(1_000);
        assert_eq!(
            gate.evaluate(input(Some(180_000), 1_000 + 1_799)),
            SizeRotationDecision::WithinMinInterval { remaining_secs: 1 }
        );
        assert_eq!(
            gate.evaluate(input(Some(180_000), 1_000 + 1_800)),
            SizeRotationDecision::Rotate {
                observed_context_tokens: 180_000,
                threshold_tokens: 150_000,
            }
        );
    }

    #[test]
    fn enforces_failure_backoff_without_blocking_after_a_successful_rotation() {
        let mut gate = CoordinatorSizeRotationGate::default();
        gate.record_failure(2_000);
        assert_eq!(
            gate.evaluate(input(Some(180_000), 2_000 + 299)),
            SizeRotationDecision::WithinFailureBackoff { remaining_secs: 1 }
        );
        assert_eq!(
            gate.evaluate(input(Some(180_000), 2_000 + 300)),
            SizeRotationDecision::Rotate {
                observed_context_tokens: 180_000,
                threshold_tokens: 150_000,
            }
        );
    }

    #[test]
    fn requires_terminal_backend_session_enrollment_and_live_flag() {
        let gate = CoordinatorSizeRotationGate::default();

        let mut chat = input(Some(200_000), 1_000);
        chat.backend = CoordinatorBackend::Chat;
        assert_eq!(gate.evaluate(chat), SizeRotationDecision::UnsupportedBackend);

        let mut unenrolled = input(Some(200_000), 1_000);
        unenrolled.session_enrolled = false;
        assert_eq!(gate.evaluate(unenrolled), SizeRotationDecision::ExperimentInactive);

        let mut killed = input(Some(200_000), 1_000);
        killed.flag_active = false;
        assert_eq!(gate.evaluate(killed), SizeRotationDecision::ExperimentInactive);
    }
}
