// Runtime escape hatch for conflict routing into existing revisions.
use crate::FeatureFlagSpec;

pub const RANK: u32 = 110;
pub const CONFLICT_ABSORB_INTO_PENDING_REVISION_FLAG: &str = "conflict_absorb_into_pending_revision";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CONFLICT_ABSORB_INTO_PENDING_REVISION_FLAG,
    description: "Let pending or running revisions absorb merge conflicts. Disable to create dedicated conflict revisions in FIFO order.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
