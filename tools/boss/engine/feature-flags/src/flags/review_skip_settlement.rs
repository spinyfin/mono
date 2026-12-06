use crate::FeatureFlagSpec;

pub const RANK: u32 = 345;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "review_skip_settlement",
    description: "Settle skipped reviews by clearing superseded admission waits. Carry clean merge clearance to a no-op head only after verifying it against a clean-reviewed baseline. Cycle limits still require explicit review. Disable at runtime to restore legacy skip recording for subsequent completions; recorded clearance remains valid. Automatic readmission and non-explicit admission remain suppressed for a head with a recorded skip regardless of this flag; explicit review starts remain available. Card skip labels, skip wait wording, and app summary overrides are not flag-controlled: a recorded skip still names why review was skipped rather than a generic reservation.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
