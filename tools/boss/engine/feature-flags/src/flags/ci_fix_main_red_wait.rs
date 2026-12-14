// Runtime kill switch gating main-red CI-fix waiting, verification, auto-resume,
// and duplicate-spawn suppression.

use crate::FeatureFlagSpec;

/// Feature flag name gating main-red CI-fix wait behaviour.
pub const CI_FIX_MAIN_RED_WAIT_FLAG: &str = "ci_fix_main_red_wait";

pub const RANK: u32 = 1007;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FIX_MAIN_RED_WAIT_FLAG,
    description: "When a CI-fix worker declares a main-red reproduction via `boss propose done \
        --outcome blocked --main-red-commit <sha> --main-red-check <check>`, verify against \
        main's own CI status. If main is red for that check, move the revision to a waiting \
        state without charging CI-fix budget or raising an owner question, suppress duplicate \
        CI-fix spawns for PRs failing only that check while main stays red, and automatically \
        redispatch waiting items once a later main build passes the check. DEFAULT ON: set \
        false to fall back to ordinary blocked-failure handling and disable main-red polling \
        and spawn suppression at runtime.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
