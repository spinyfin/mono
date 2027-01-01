use crate::FeatureFlagSpec;

pub const ROUTE_DRIVER_CODEX_FLAG: &str = "route_driver_codex";
pub const RANK: u32 = 2013;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTE_DRIVER_CODEX_FLAG,
    description: "Allow Codex as an automatic routing candidate. Off is the owner's switch: Codex is never automatically routed, though an owner pin or an enabled trial can still reach it. Unset is derived from the traffic split until first enable.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
