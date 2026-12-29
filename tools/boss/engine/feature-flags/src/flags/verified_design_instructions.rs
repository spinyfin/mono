use crate::FeatureFlagSpec;

pub const VERIFIED_DESIGN_INSTRUCTIONS_FLAG: &str = "verified_design_instructions";
pub const RANK: u32 = 471;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: VERIFIED_DESIGN_INSTRUCTIONS_FLAG,
    description: "Capture immutable design instruction evidence and enable on-demand resolution, including GitHub comment reads. DEFAULT ON. Turn off to stop capture and resolution immediately. Does not change plan approval or scope questions.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
