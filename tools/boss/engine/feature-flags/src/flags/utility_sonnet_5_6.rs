use crate::FeatureFlagSpec;

pub const UTILITY_SONNET_5_6_FLAG: &str = "utility_sonnet_5_6";
pub const RANK: u32 = 2003;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: UTILITY_SONNET_5_6_FLAG,
    description: "Run pane summaries (UtilityTask::PaneSummary) on Claude Sonnet 5.6 at low effort. DEFAULT ON. Turn off to send them to Claude Sonnet 4.6 with the previous 60-token request shape again, from the next call, with no restart. A BOSS_UTILITY_MODEL_PANE_SUMMARY override wins either way. Does not change ReviewGuide.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
