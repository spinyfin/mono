use crate::FeatureFlagSpec;

pub const REVIEW_REQUIRED_CHANGE_ACCOUNTING_FLAG: &str = "review_required_change_accounting";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_REQUIRED_CHANGE_ACCOUNTING_FLAG,
    description: "Require the report on assigned review findings to account for every change of a finding that lists two or more, and refuse an unfixed change that no deferred-scope or finding-disposition declaration covers. OFF accepts a report that accounts only for whole findings.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
