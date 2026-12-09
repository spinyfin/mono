// Feature flag `worker_proposals`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 150;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_proposals",
    description: "Gate the remaining proposal migrations together with their per-seam flags: PR creation, automation outcomes, completion declarations, and follow-up fallback-hit counting. Blocker, effort-escalation, deferred-scope and follow-up proposal guidance is unconditional; this flag does not gate proposal submission.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
