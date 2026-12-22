use crate::FeatureFlagSpec;

pub const COORDINATOR_MESSAGE_WITHDRAWAL_FLAG: &str = "coordinator_message_withdrawal";
pub const RANK: u32 = 467;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_MESSAGE_WITHDRAWAL_FLAG,
    description: "Allow withdrawing one queued coordinator chat message by its client id. Disable to retain the previous queue behavior; confirmed withdrawals remain cancelled.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
