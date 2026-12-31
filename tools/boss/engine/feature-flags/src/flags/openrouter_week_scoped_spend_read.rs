use crate::FeatureFlagSpec;

pub const RANK: u32 = 2018;
pub const OPENROUTER_WEEK_SCOPED_SPEND_READ_FLAG: &str = "openrouter_week_scoped_spend_read";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENROUTER_WEEK_SCOPED_SPEND_READ_FLAG,
    description: "Read only the current week's OpenRouter runs, through an index, when totalling weekly spend. Off restores the query that reads every run.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
