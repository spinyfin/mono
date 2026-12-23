use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_AUTO_REVIEW_FLAG: &str = "coordinator_codex_auto_review";
pub const RANK: u32 = 463;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_AUTO_REVIEW_FLAG,
    description: "Enable Codex automatic approval review (approvals_reviewer = \"auto_review\") for routine coordinator and research child requests. Default on. Commands that need the user's consent cannot show an approval card while it is on, so they are refused and handed to the user to run. Disable to restore approval cards for them on the next fresh or replacement session; existing sessions keep their launch policy.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
