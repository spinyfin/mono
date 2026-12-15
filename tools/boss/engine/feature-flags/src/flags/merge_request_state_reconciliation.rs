use crate::FeatureFlagSpec;

pub const MERGE_REQUEST_STATE_RECONCILIATION_FLAG: &str = "merge_request_state_reconciliation";

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_REQUEST_STATE_RECONCILIATION_FLAG,
    description: "Let the macOS app settle a pending merge request when a fresh engine merge intent \
         arrives for the same PR, including after a lost reply or disconnect. Turn off to restore \
         reply-only settlement of the app's pending merge request.",
    category: "merge",
    default_enabled: true,
    capability_id: None,
};
