use crate::FeatureFlagSpec;

pub const ZERO_SHARE_CAPABILITY_FALLBACK_FLAG: &str = "zero_share_capability_fallback";
pub const RANK: u32 = 1031;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ZERO_SHARE_CAPABILITY_FALLBACK_FLAG,
    description: "When every driver capable of a work kind (for example conflict resolution or CI remediation) holds a 0% traffic share, dispatch to the first capable eligible driver instead of refusing. DEFAULT ON. Kill switch: set false to restore strict zero-means-zero routing.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
