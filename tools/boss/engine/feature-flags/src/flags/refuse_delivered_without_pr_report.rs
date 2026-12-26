use crate::FeatureFlagSpec;

pub const RANK: u32 = 223;
pub const REFUSE_DELIVERED_WITHOUT_PR_REPORT_FLAG: &str = "refuse_delivered_without_pr_report";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REFUSE_DELIVERED_WITHOUT_PR_REPORT_FLAG,
    description: "Refuse `boss propose done --outcome delivered` synchronously when proposal_only_pr_reports is enabled and the live execution has no applied pr-created proposal, leaving the run live for a retry after reporting the PR. Turn off to accept the declaration and let finalize fail it visibly while keeping proposal_only_pr_reports enabled.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
