// Feature flag `run_report_limit_resolution`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 2017;

/// Name of the flag, for readers outside this crate.
pub const RUN_REPORT_LIMIT_RESOLUTION_FLAG: &str = "run_report_limit_resolution";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: RUN_REPORT_LIMIT_RESOLUTION_FLAG,
    description: "End a run whose completion report was refused at the per-run submission limit. The \
         engine checks what the run delivered, then accepts the report or ends the run as blocked \
         with a question to the repo owner, and frees the worker slot. It does this right after \
         the refusal; the 30-second finalize sweep finishes the job if that attempt fails or the \
         engine restarts, and stops waiting 5 minutes after the refusal. Off restores the plain \
         refusal, which leaves the run live until someone acts.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
