use crate::FeatureFlagSpec;

pub const RANK: u32 = 2015;
pub const HONOR_BLOCKED_DECLARATIONS_FLAG: &str = "honor_blocked_declarations";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: HONOR_BLOCKED_DECLARATIONS_FLAG,
    description: "Act on a worker's honest 'I cannot finish'. Completion gates that guard success claims (merge-queue CI evidence, review outcomes, finding confirmation) do not refuse blocked or waiting-prerequisites; an unanswered link-prerequisite question resumes the item once the named task is done; a run that filed `propose blocked` and then stopped is recorded as blocked and releases its slot; and a reminder held for an unresolved worker signal is escalated after a time limit. Default ON; off restores the previous refusals and indefinite holds.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
