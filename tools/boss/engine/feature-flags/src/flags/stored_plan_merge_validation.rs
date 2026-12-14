// Feature flag `stored_plan_merge_validation`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the stored-plan merge-time validation feature flag.
pub const STORED_PLAN_MERGE_VALIDATION_FLAG: &str = "stored_plan_merge_validation";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: STORED_PLAN_MERGE_VALIDATION_FLAG,
    description: "Validate stored project plans at design-merge materialisation against the design \
         task's current PR binding and full project-plan rules (duplicate titles, footprint limits, \
         and graph against existing project tasks). Kill switch: set false to skip the stale-PR \
         check and full stored-plan re-validation, falling back to converting the stored plan and \
         running only the entry cap, handle, and cycle checks.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
