use crate::FeatureFlagSpec;

/// Gates observing and recording PR draft state transitions from GitHub probes,
/// including requesting `isDraft` in the shallow PR probe query.
pub const PR_DRAFT_STATE_OBSERVATION_FLAG: &str = "pr_draft_state_observation";

pub const RANK: u32 = 2014;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PR_DRAFT_STATE_OBSERVATION_FLAG,
    description: "Record PR draft state changes observed on GitHub (publish and return to draft) for work item history, and request isDraft in shallow PR probes. Off skips recording and omits isDraft from shallow probes.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
