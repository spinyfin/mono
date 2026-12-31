use crate::FeatureFlagSpec;

pub const PROJECT_PLAN_DECISION_SUMMARIES_FLAG: &str = "project_plan_decision_summaries";
pub const RANK: u32 = 351;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_DECISION_SUMMARIES_FLAG,
    description: "Require short, complete versions of a stuck plan's cause and tradeoff, so the owner question leads with them; over-long versions are refused. Default ON. Off accepts convergence escalations without them; the full passages are still shown.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
