use crate::FeatureFlagSpec;

pub const RANK: u32 = 222;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "proposal_only_pr_reports",
    description: "Under worker_terminal_protocol, ignore PR artifacts and driver prose, skip PR-only remote collection, and require an applied association-verified pr-created report for declared PR delivery, including revisions. Turn off to restore legacy readers and declared-delivery fallback for old workers; accepted proposals remain durable.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
