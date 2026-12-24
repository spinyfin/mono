use crate::FeatureFlagSpec;

// Kill switch for bringing a PR with an old base up to date before it is
// submitted to GitHub's merge queue. Default on.
pub const MERGE_BASE_FRESHNESS_UPDATE_FLAG: &str = "merge_base_freshness_update";
pub const RANK: u32 = 2011;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_BASE_FRESHNESS_UPDATE_FLAG,
    description: "Before submitting a requested merge to GitHub's native merge queue, rebase a PR whose passing \
        CI ran against a base older than `merge.freshness_max_base_age_hours` onto the latest base, wait for \
        required checks on the new head, then submit. At most once per merge request. Disable to submit at once.",
    category: "merge",
    default_enabled: true,
    capability_id: None,
};
