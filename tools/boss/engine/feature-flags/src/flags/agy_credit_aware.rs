use crate::FeatureFlagSpec;

pub const AGY_CREDIT_AWARE_FLAG: &str = "agy_credit_aware";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AGY_CREDIT_AWARE_FLAG,
    description: "Acquire and retain Antigravity AI-credit balances and explicit spending preferences alongside quota readings. Turn off to stop new /credits polling and produce quota-only readings immediately, without a restart. Turning off also omits owner spending preferences from newly provisioned worker and probe homes and their pinned session settings. Fresh enabled positive credits also release Antigravity subscription holds and pacing; actual refusals while on credits remain blocking. Turning off immediately restores quota-only dispatch policy.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
