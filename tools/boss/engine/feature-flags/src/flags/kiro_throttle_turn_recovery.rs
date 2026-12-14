// Feature flag `kiro_throttle_turn_recovery`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const KIRO_THROTTLE_TURN_RECOVERY_FLAG: &str = "kiro_throttle_turn_recovery";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KIRO_THROTTLE_TURN_RECOVERY_FLAG,
    description: "Detect a Kiro turn that ended on a structured throttle refusal (displayError with \
         errorType ClientThrottleError or retryErrorType THROTTLING, then turn_end error). Hold Kiro \
         dispatch for the throttle window, then resume the same session in place, releasing the empty \
         placeholder prompt Kiro leaves behind; escalate to the bounded transient policy after three \
         in-place resumes. While any Kiro rate-limit hold is pending, the worker card shows the wait. \
         DEFAULT ON; off restores the earlier pane-text and retry-log detection only.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
