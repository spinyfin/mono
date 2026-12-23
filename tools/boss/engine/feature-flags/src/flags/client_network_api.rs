use crate::FeatureFlagSpec;

pub const CLIENT_NETWORK_API_FLAG: &str = "client_network_api";
pub const RANK: u32 = 491;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_NETWORK_API_FLAG,
    description: "Accept Tailscale client API connections and authenticated remote requests. Disable to reject remote traffic and close active remote streams; local sockets remain available.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};
