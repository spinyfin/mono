use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;

pub const DESIGN_PLAN_ANSWER_RESTART_FLAG: &str = "design_plan_answer_restart";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DESIGN_PLAN_ANSWER_RESTART_FLAG,
    description: "Restart a stopped design when the owner answers its plan card or a declared-incomplete stop card \
                  on a PR-bound design. The answer queues the revising or re-run execution (also for a design that \
                  already has its PR), settles the stop the earlier run declared while waiting, and records the \
                  question and answer in the brief. A linked revision revises in the design's place, and an unlinked \
                  live revision blocks restarting on the same PR while finished in_review revisions do not. OFF \
                  restores the previous behaviour: plan-card answers only set the design to Todo (and a \"worker \
                  could not finish\" card can follow), and stop-card re-runs neither queue a bound-PR writer run \
                  nor refuse the answer.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
