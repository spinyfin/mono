// Feature flag `durable_experiment_family_arms`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the kill switch on durable experiment arms.
pub const DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG: &str = "durable_experiment_family_arms";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 2002;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG,
    description: "Assign each PR family its arm in a token experiment once, in the database, before a \
         prompt is composed, and keep that arm for every later launch and review decision, including \
         after the split flag changes or the experiment is stopped and restarted. DEFAULT ON. Kill \
         switch: set false to stop reading and writing family assignments at launch, so each \
         execution's first launch draws from the current flags again. Assignments already stored are \
         kept and apply again when this is turned back on.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
