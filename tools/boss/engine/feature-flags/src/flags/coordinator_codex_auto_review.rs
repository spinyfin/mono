use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_AUTO_REVIEW_FLAG: &str = "coordinator_codex_auto_review";
pub const RANK: u32 = 463;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_AUTO_REVIEW_FLAG,
    description: "Enable Codex automatic approval review (approvals_reviewer = \"auto_review\") for routine coordinator and research child requests alongside engine-mediated research workspace leases. Default on. Disable to restore manual user approval prompts on the next fresh or replacement session and refuse new research workspace leases; existing sessions keep their launch policy.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
