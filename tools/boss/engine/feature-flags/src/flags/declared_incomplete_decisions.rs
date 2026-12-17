use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const DECLARED_INCOMPLETE_DECISIONS_FLAG: &str = "declared_incomplete_decisions";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DECLARED_INCOMPLETE_DECISIONS_FLAG,
    description: "Create coordinator-first decisions when a worker on an autostart or active row (not human-driven) declares it could not finish. Allow one coordinator rerun per unchanged brief, then escalate to the owner. Default ON; off restores bare failure handling and disables coordinator rerun and park actions for these decisions.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
