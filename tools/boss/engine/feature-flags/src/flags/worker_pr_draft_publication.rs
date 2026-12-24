use crate::FeatureFlagSpec;

/// Gates creation only. Drafts the engine already owns are still published
/// with this off.
pub const WORKER_PR_DRAFT_PUBLICATION_FLAG: &str = "worker_pr_draft_publication";

pub const RANK: u32 = 571;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_PR_DRAFT_PUBLICATION_FLAG,
    description: "Workers open new PRs as drafts and the engine marks them ready once the work is delivered and required checks pass. Off restores normal PR creation; drafts already opened are still published.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
