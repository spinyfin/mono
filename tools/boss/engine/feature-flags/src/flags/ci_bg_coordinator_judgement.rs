// Runtime feature flag gating background-coordinator judgement for ambiguous CI
// failures, fair-test attempt refunds, and exhausted CI-repair budgets.

use crate::FeatureFlagSpec;

/// Feature flag name gating background-coordinator CI failure and budget judgement.
pub const CI_BG_COORDINATOR_JUDGEMENT_FLAG: &str = "ci_bg_coordinator_judgement";

pub const RANK: u32 = 1005;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_BG_COORDINATOR_JUDGEMENT_FLAG,
    description: "Ask the headless background coordinator to judge ambiguous CI job failures \
        (infrastructure vs code vs unclear), decide whether to refund a CI-fix attempt whose \
        follow-up build failed unclearly, and decide at CI-budget exhaustion whether to grant \
        at most one focused extra repair attempt per PR. DEFAULT OFF: when off (or when the \
        background coordinator is unavailable or times out), behaviour is identical to the \
        deterministic path. Toggleable at runtime via `bossctl flags`.",
    category: "ci",
    default_enabled: false,
    capability_id: None,
};
