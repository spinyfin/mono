use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_AUTO_REVIEW_FLAG: &str = "coordinator_codex_auto_review";
pub const RANK: u32 = 463;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_AUTO_REVIEW_FLAG,
    description: "Enable Codex automatic approval review (approvals_reviewer = \"auto_review\") for coordinator and research child requests. Default off, because commands that need the user's consent cannot show an approval card while it is on: they are refused and handed to the user to run. Takes effect on the next fresh or replacement session; existing sessions keep their launch policy.",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
