use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Key of the re-review minimum-size experiment: a revision push that changes
/// fewer than [`MIN_REVIEW_CHANGED_LINES_TREATMENT`] lines since the last
/// reviewed commit does not trigger a re-review.
pub const MIN_REVIEW_CHANGED_LINES_EXPERIMENT: &str = "min_review_changed_lines";

/// Splits [`MIN_REVIEW_CHANGED_LINES_EXPERIMENT`] between half of families and all.
pub const MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG: &str = "min_review_changed_lines_ab_split";

/// The changed-line floor a treated family's re-review gate uses. A push that
/// changes fewer lines than this since the last reviewed commit is skipped.
/// Fixed for the life of the key: a different floor is a new experiment.
pub const MIN_REVIEW_CHANGED_LINES_TREATMENT: u64 = 10;

pub const RANK: u32 = 490;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
    description: "Experiment `min_review_changed_lines` (token-consumption investigation R2 step 2; lane \
             `pre_merge_review`). For treated PR families, a revision push that changes fewer than 10 lines \
             since the last reviewed commit does not trigger a re-review, and is recorded with the existing \
             no-op skip outcome. A PR's first review is never skipped. A larger `BOSS_MIN_REVIEW_CHANGED_LINES` \
             setting still applies to treated families, and it applies unchanged to control families. Which PR \
             families are treated is decided by `min_review_changed_lines_ab_split`, and every launch records \
             its family's arm in the execution's launch record. Has no effect while `token_experiments` is \
             off, and is held back while an earlier-registered experiment in the `pre_merge_review` lane is splitting. \
             DEFAULT OFF: ships inert. Kill switch: set false and the next push uses today's threshold.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    500,
    FeatureFlagSpec {
        name: MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG,
        description: "Run `min_review_changed_lines` as an A/B experiment on half of PR families, chosen by a \
             stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews \
             and guides share one arm. On: half of families are treated and the rest are control. Off: every \
             family is treated. Has no effect while `min_review_changed_lines` is off. DEFAULT ON, so \
             switching `min_review_changed_lines` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 110;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
    lane: Some(ExperimentLane::PreMergeReview),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "pre_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
