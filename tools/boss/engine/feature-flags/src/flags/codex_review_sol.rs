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


/// Codex Light/Standard pre-merge leaf reviewers use Sol, at unchanged effort.
pub const CODEX_REVIEW_SOL_EXPERIMENT: &str = "codex_review_sol";

/// Splits [`CODEX_REVIEW_SOL_EXPERIMENT`] independently of delta re-review.
pub const CODEX_REVIEW_SOL_AB_SPLIT_FLAG: &str = "codex_review_sol_ab_split";

pub const EXPERIMENT_PRIORITY: u32 = 65;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
        key: CODEX_REVIEW_SOL_EXPERIMENT,
        lane: None,
        requires: &["review_batch_fanout"],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "pre_merge_review",
            // Review providers are independent of the family's author driver.
            // Enrol every family; only eligible Codex members change model.
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
