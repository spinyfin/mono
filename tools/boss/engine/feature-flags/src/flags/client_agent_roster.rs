use crate::FeatureFlagSpec;

pub const CLIENT_AGENT_ROSTER_FLAG: &str = "client_agent_roster";
pub const RANK: u32 = 493;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_AGENT_ROSTER_FLAG,
    description: "Publish bounded agent metadata independently of the phone chat transcript. \
        Default on; disable to restore count-only state frames and transcript-based agent details.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};
