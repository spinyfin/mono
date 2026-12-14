use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "kiro_verified_resume",
    description: "Recognize interrupted Kiro connections at the idle prompt and verify network/throttle resume with native turn starts. Exhausted network retries preserve the worker for inspection. Turn off to restore the previous strict detector and unverified delivery.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
