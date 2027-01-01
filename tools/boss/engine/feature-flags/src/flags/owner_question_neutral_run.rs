use crate::FeatureFlagSpec;

pub const OWNER_QUESTION_NEUTRAL_RUN_FLAG: &str = "owner_question_neutral_run";
pub const RANK: u32 = 471;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OWNER_QUESTION_NEUTRAL_RUN_FLAG,
    description: "Treat runs ending with an owner question as neutral (terminal_cause = 'awaiting_owner_answer') instead of failed runs in failure streaks, restart/churn limits, and Sol escalation. DEFAULT ON. Turn off to stop recording the cause/waiting text and count existing awaiting_owner_answer rows again.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
