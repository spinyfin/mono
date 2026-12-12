// Feature flag `bg_coordinator_resume_answers`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for background-coordinator resume-type owner-disposition answers.
pub const BG_COORDINATOR_RESUME_ANSWERS_FLAG: &str = "bg_coordinator_resume_answers";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 468;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_RESUME_ANSWERS_FLAG,
    description: "Allow the unattended background coordinator to answer resume-type \
         multiple-choice options (rebase and fix, retry, continue the same work) on \
         owner-disposition cards. Park, archive, discard, and remove-dependency stay \
         owner-only. DEFAULT OFF: when off, any card that offers a non-resume disposition \
         is refused as human-only and must be forwarded. Kill switch: set false to restore \
         that forwarding behaviour immediately (`bossctl flags set bg_coordinator_resume_answers off`).",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
