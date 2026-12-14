use crate::FeatureFlagSpec;

pub const MERGE_MUTATION_RATE_LIMIT_GUARD_FLAG: &str = "merge_mutation_rate_limit_guard";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_MUTATION_RATE_LIMIT_GUARD_FLAG,
    description: "Protect GitHub's merge mutations from retry storms. When on, a rate-limited or unanswered merge withdrawal pauses pending withdrawals engine-wide for a cooldown, other failed withdrawals back off exponentially per PR instead of retrying every poller pass, withdrawals skip dequeue and disable-auto-merge calls when nothing is queued or armed, and a rate-limited or unanswered merge request does not fall through to another merge mechanism. Turn off to restore the previous behaviour.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
