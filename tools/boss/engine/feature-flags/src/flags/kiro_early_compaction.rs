use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "kiro_early_compaction",
    description: "Compact new Kiro workers at 20% context usage (about 200k tokens on qualified 1M models). Off restores Kiro defaults on the next launch. Existing sessions retain their launch policy. Compare Kiro peak context, compactions and credits before/after in Token Usage.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
