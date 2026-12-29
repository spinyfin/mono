use crate::FeatureFlagSpec;

pub const OPERATOR_HOST_PROVISIONING_FLAG: &str = "operator_host_provisioning";
pub const RANK: u32 = 495;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPERATOR_HOST_PROVISIONING_FLAG,
    description: "Run operator host registration and probing in the engine. DEFAULT ON. \
        When off, AddHost and ProbeHost return disabled-by-flag before changing a host, \
        and bossctl uses its previous terminal provisioning path.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};
