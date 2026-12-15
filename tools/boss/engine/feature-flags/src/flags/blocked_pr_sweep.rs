// Kill switch for the periodic blocked-PR sweep (diagnosis + dead-revision
// re-dispatch).

use crate::FeatureFlagSpec;

/// Feature flag name gating the merge poller's blocked-PR sweep.
pub const BLOCKED_PR_SWEEP_FLAG: &str = "blocked_pr_sweep";

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BLOCKED_PR_SWEEP_FLAG,
    description: "Run the periodic blocked-PR sweep at the end of each merge-poller pass, \
        storing why each Review-lane card is blocked or stalled in pr_blocked_diagnoses and \
        re-dispatching dead todo revisions within the per-head budget. DEFAULT ON. Kill switch: \
        set off (`bossctl flags set blocked_pr_sweep off`) to stop the sweep and dead-revision \
        re-dispatches immediately with no restart or DB edit.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
