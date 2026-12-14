// Feature flag `review_verdict_findings_recovery`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const REVIEW_VERDICT_FINDINGS_RECOVERY_FLAG: &str = "review_verdict_findings_recovery";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_VERDICT_FINDINGS_RECOVERY_FLAG,
    description: "Mint an automatic review-finding revision whenever a warranted verdict leaves \
         any in-scope finding (even when the severity-crossing finding was partitioned to a \
         scope decision) and run the periodic sweep that recovers unmaterialized warranted \
         verdicts. Turn off to skip the recovery sweep and restore the previous minting \
         condition requiring remaining ordinary findings to pass the severity bar on their own.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
