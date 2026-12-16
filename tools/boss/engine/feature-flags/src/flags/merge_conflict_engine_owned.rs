// Feature flag `merge_conflict_engine_owned`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_CONFLICT_ENGINE_OWNED_FLAG: &str = "merge_conflict_engine_owned";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_CONFLICT_ENGINE_OWNED_FLAG,
    description: "Resolving a merge conflict found during a requested merge is the engine's job, whoever \
         reports it: a merge-queue rejection or a refused merge keeps the request, shows the card as \
         resolving, starts conflict resolution even when GitHub still reads the PR as mergeable, and merges \
         again only after that resolution. Turn off to restore the previous behaviour, where those reports \
         started nothing until GitHub reported the PR as conflicting and could ask for the merge again. Also \
         covers failing checks under a standing request: while the engine repairs them, the card says so instead \
         of asking you to fix them.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
