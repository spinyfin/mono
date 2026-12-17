use crate::FeatureFlagSpec;

pub const MERGE_MAIN_SNAPSHOT_RECOVERY_FLAG: &str = "merge_main_snapshot_recovery";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_MAIN_SNAPSHOT_RECOVERY_FLAG,
    description: "Recover main comparison snapshots after engine rebases and repairs; keep merge requests active and retry missing evidence with backoff. Disable to restore the previous missing-snapshot hand-back policy.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
