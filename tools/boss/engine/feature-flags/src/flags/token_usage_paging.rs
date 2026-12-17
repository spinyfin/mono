use crate::FeatureFlagSpec;

pub const TOKEN_USAGE_PAGING_FLAG: &str = "token_usage_paging";
pub const RANK: u32 = 1041;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: TOKEN_USAGE_PAGING_FLAG,
    description: "Send the Token Usage window aggregates and pages of rows, and tell it when usage changes. DEFAULT ON. Turn off to send every row on each request; the window then refreshes on a 60 s timer.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
