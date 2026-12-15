// Runtime kill switch gating automatic withdrawal of open progression
// questions on recorded premise changes and merge-poller probing of PRs held
// on `awaiting_operator_answer`.

use crate::FeatureFlagSpec;

/// Feature flag name gating progression-question premise withdrawal and
/// awaiting-answer PR observation.
pub const PROGRESSION_QUESTION_PREMISE_WITHDRAWAL_FLAG: &str = "progression_question_premise_withdrawal";

pub const RANK: u32 = 1008;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROGRESSION_QUESTION_PREMISE_WITHDRAWAL_FLAG,
    description: "Withdraw open progression questions and restore item state when a recorded \
        premise no longer holds (status change, dependency edit, PR head/CI/mergeability change, \
        or merged/closed PR), and probe PRs held on `awaiting_operator_answer` from the merge \
        poller to detect those changes. DEFAULT ON. Kill switch: set false to restore the \
        previous behaviour immediately \
        (`bossctl flags set progression_question_premise_withdrawal false`).",
    category: "progression",
    default_enabled: true,
    capability_id: None,
};
