// Feature flag `hold_design_worker_while_plan_pending`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for holding a design worker (no nudges, declaration asks, or
/// undeclared parks) while its submitted project plan awaits editorial review
/// or an owner decision.
pub const HOLD_DESIGN_WORKER_WHILE_PLAN_PENDING_FLAG: &str = "hold_design_worker_while_plan_pending";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 348;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: HOLD_DESIGN_WORKER_WHILE_PLAN_PENDING_FLAG,
    description: "While a design worker's submitted project plan is pending editorial review or an \
         owner decision, skip nudges, declaration asks, and undeclared parks so the run keeps its \
         slot until the decision is delivered. DEFAULT ON. Kill switch: set false to restore the \
         previous nudge and declaration behaviour without turning off background_coordinator \
         (`bossctl flags set hold_design_worker_while_plan_pending off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
