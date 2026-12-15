// Feature flag `run_done_stuck_run_backstop`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "run_done_stuck_run_backstop",
    description: "Bound the run-done backstop's wait for a turn boundary. Without this, a run that \
         has not declared `boss propose done` is asked only at a driver Stop with no tool in \
         flight, so a driver that never reports that boundary (an agy parent left at \
         fullyIdle=false by a backgrounded command, an unbalanced PreToolUse, a child tool event \
         after the parent Stop) is held silently forever. With this on, once the driver has sent \
         no hook for 45 minutes with a tool in flight, or 20 minutes after a tool completes, the engine asks without waiting for a Stop (a non-interrupting \
         write the pane posture guard admits), counts the ask on the normal breaker, and parks \
         the run with a run_undeclared attention when nothing comes back. Off restores the \
         unbounded Stop wait exactly.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
