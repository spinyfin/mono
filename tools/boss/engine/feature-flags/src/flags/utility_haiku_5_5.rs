use crate::FeatureFlagSpec;

pub const UTILITY_HAIKU_5_5_FLAG: &str = "utility_haiku_5_5";
pub const RANK: u32 = 2002;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: UTILITY_HAIKU_5_5_FLAG,
    description: "Run the engine's own Haiku utility calls (live status, comment-intent and coordinator-thread classification) on Claude Haiku 5.5 at low effort. DEFAULT ON. Turn off to send them to Claude Haiku 4.5 again, from the next call, with no restart. A BOSS_UTILITY_MODEL_<TASK> override wins either way.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
