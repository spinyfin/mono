use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const BEDROCK_OPENCODE_ACP_FLAG: &str = "bedrock_opencode_acp";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_OPENCODE_ACP_FLAG,
    description: "Launch new Bedrock workers with opencode over ACP. Off restores Codex immediately; recorded runs retain their launch harness.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
