use crate::FeatureFlagSpec;

pub const RANK: u32 = 2018;

pub const OPENROUTER_RESPONSE_HOST_CHECK_FLAG: &str = "openrouter_response_host_check";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENROUTER_RESPONSE_HOST_CHECK_FLAG,
    description: "Refuse an OpenRouter response that no approved host can be verified to have served. Off: DeepSeek responses are not refused on host name (the serving host is still recorded) and every other OpenRouter model pin is refused. Request routing restrictions (approved endpoints, zero data retention, no data collection) apply either way. Takes effect on newly provisioned runs.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
