// Runtime kill switch for resolving merge-queue CI captures that lack a
// stable Buildkite job key when a CI-fix worker submits head CI proof.

use crate::FeatureFlagSpec;

/// Feature flag name gating job-key resolution for unkeyed queue CI captures.
pub const QUEUE_CI_UNKEYED_JOB_RESOLUTION_FLAG: &str = "queue_ci_unkeyed_job_resolution";

pub const RANK: u32 = 1043;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: QUEUE_CI_UNKEYED_JOB_RESOLUTION_FLAG,
    description: "When a merge-queue CI-fix worker delivers with engine-verified head CI and a \
        captured failing Buildkite job has no stable job key (the step lookup failed at capture), \
        look the step key up again from the captured build, falling back to the captured \
        `buildkite/<pipeline>/<step>` status context, then require that step to pass in full on \
        the PR head as usual. DEFAULT ON: set false to refuse head CI proof for unkeyed \
        captures, as before.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
