use crate::FeatureFlagSpec;

/// Kill switch for correcting refused single-call review guides.
pub const REVIEW_GUIDE_SINGLE_CALL_CORRECTION_FLAG: &str = "review_guide_single_call_correction";

pub const RANK: u32 = 349;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_GUIDE_SINGLE_CALL_CORRECTION_FLAG,
    description: "Let a single-call review guide correct a reply the validator refused: up to two more model calls that show the refused reply and the exact errors, and a Retry that starts from the last refused reply. Turning it off restores one regeneration for wording errors only, and a Retry that starts afresh.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
