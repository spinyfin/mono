use crate::FeatureFlagSpec;

pub const RANK: u32 = 110;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "driver_credential_availability",
    description: "Hold drivers with missing or invalid host credentials until an authentication probe succeeds, without consuming work-item retries.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
