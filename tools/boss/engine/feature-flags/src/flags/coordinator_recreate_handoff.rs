// Feature flag `coordinator_recreate_handoff`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the handoff-replacement kill switch for remote recreation of `main`.
pub const COORDINATOR_RECREATE_HANDOFF_FLAG: &str = "coordinator_recreate_handoff";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 478;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_RECREATE_HANDOFF_FLAG,
    description: "Recreate the `main` coordinator from the remote RecreateInstance call \
         through the handoff replacement, so it can write down unsaved context first. \
         DEFAULT ON. Off: stop the session and start a new one without a handoff.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
