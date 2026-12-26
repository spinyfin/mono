use crate::FeatureFlagSpec;

pub const RANK: u32 = 1003;
pub const BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_FLAG: &str = "bedrock_opencode_skip_low_reasoning_effort";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_FLAG,
    description: "Render the Bedrock OpenCode model with reasoning=false so opencode stops injecting the unqualified Amazon Nova maxReasoningEffort=\"low\" request field. Off restores reasoning=true and the previous low-effort request shape for new runs.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
