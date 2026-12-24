use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;

pub const DESIGN_PLAN_ANSWER_RESTART_FLAG: &str = "design_plan_answer_restart";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DESIGN_PLAN_ANSWER_RESTART_FLAG,
    description: "Restart a stopped design when the owner answers its plan card. The answer queues the revising run \
                  (also for a design that already has its PR), settles the stop the earlier run declared while \
                  waiting, and records the question and answer in the brief. A revision linked to the card revises \
                  in the design's place. OFF restores the previous behaviour: the design is only set to Todo, and \
                  a \"worker could not finish\" card can follow the answer.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
