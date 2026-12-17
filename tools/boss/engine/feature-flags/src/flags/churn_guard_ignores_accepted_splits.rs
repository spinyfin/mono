// Kill switch for leaving accepted over-limit splits out of the churn counts.

use crate::FeatureFlagSpec;

pub const CHURN_GUARD_IGNORES_ACCEPTED_SPLITS_FLAG: &str = "churn_guard_ignores_accepted_splits";

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CHURN_GUARD_IGNORES_ACCEPTED_SPLITS_FLAG,
    description: "Do not count a run that ended in an accepted over-limit split as a failed run when the \
                  redispatch churn guard decides whether to stop re-dispatching an item. The run counts again \
                  if the split's first pull request task is archived or deleted without completing. DEFAULT ON. \
                  Kill switch: when off, every failed run counts, including split runs.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
