// Runtime kill switch gating automatic retirement of moot pending CI-fix
// attempts when head CI is green.

use crate::FeatureFlagSpec;

/// Feature flag name gating automatic retirement of moot pending CI-fix attempts.
pub const MOOT_CI_FIX_RETIREMENT_FLAG: &str = "moot_ci_fix_retirement";

pub const RANK: u32 = 1008;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MOOT_CI_FIX_RETIREMENT_FLAG,
    description: "Retire active CI-fix attempts whose revision has no live worker once head CI is \
        green (archiving the revision, abandoning the attempt, clearing the CI failure badge, and \
        unblocking queued sibling revisions). DEFAULT ON. Kill switch: set false to restore the \
        previous behaviour immediately (`bossctl flags set moot_ci_fix_retirement false`).",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
