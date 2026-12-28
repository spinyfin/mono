use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const OPENROUTER_OPENCODE_ACP_FLAG: &str = "openrouter_opencode_acp";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENROUTER_OPENCODE_ACP_FLAG,
    description: "Allow hand-pinned OpenRouter coding workers through opencode ACP, with a fixed one-worker limit. Off refuses every new OpenRouter launch and stops recording OpenRouter run usage.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
