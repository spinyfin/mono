// Feature flag `merge_intent_durable_repair_evidence`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_DURABLE_REPAIR_EVIDENCE_FLAG: &str = "merge_intent_durable_repair_evidence";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_DURABLE_REPAIR_EVIDENCE_FLAG,
    description: "When a standing merge request checks whether automatic fixes account for the PR's current \
         commit, also accept a completed run of a fix's revision whose own record shows it moved the PR to \
         that commit, even after the attempt was retired on an earlier commit or the revision was archived. \
         When no fix accounts for the commit, the ended request names the missing record. Scope review of \
         the repaired patch still runs. Turn off to restore the previous behaviour, which read only the \
         commit stored on the attempt and ended the request without naming what was missing.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
