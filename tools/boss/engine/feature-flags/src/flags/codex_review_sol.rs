use crate::{CODEX_REVIEW_SOL_AB_SPLIT_FLAG, CODEX_REVIEW_SOL_EXPERIMENT, EXPERIMENT_FLAG_CATEGORY, FeatureFlagSpec};

pub const RANK: u32 = 415;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_REVIEW_SOL_EXPERIMENT,
    description: "Experiment: Codex pre-merge leaf reviewers in Light and Standard batches use Sol at unchanged high effort. Deep, other providers, supervisors and post-merge reviews are unchanged. Independent family assignment overlaps delta_rereview; compare Codex reviews within the same delta arm. Requires token_experiments and review_batch_fanout. DEFAULT OFF: ships inert until enabled by the repo owner. Switching off restores the persisted model on the next launch.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    416,
    FeatureFlagSpec {
        name: CODEX_REVIEW_SOL_AB_SPLIT_FLAG,
        description: "Assign half of PR families to codex_review_sol treatment using a stable hash of the family and this experiment key. DEFAULT ON; off treats every family while the experiment is enabled. Assignment is independent of delta_rereview and stable across review rounds.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
