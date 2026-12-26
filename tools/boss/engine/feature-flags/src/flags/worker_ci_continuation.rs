use crate::FeatureFlagSpec;

pub const WORKER_CI_CONTINUATION_FLAG: &str = "worker_ci_continuation";

pub const RANK: u32 = 2014;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_CI_CONTINUATION_FLAG,
    description: "Let an opted-in run end as soon as its PR head is confirmed, holding the item until that PR's required checks pass. Off: no new hold is created; holds already accepted are still carried to completion.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
