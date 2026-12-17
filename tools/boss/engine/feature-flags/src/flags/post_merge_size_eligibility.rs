use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Stable key for this post-merge experiment.
pub const POST_MERGE_SIZE_ELIGIBILITY_EXPERIMENT: &str = "post_merge_size_eligibility";
/// Split this experiment between half of families and all families.
pub const POST_MERGE_SIZE_ELIGIBILITY_AB_SPLIT_FLAG: &str = "post_merge_size_eligibility_ab_split";

pub const RANK: u32 = 450;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: POST_MERGE_SIZE_ELIGIBILITY_EXPERIMENT,
    description: "A treated family gets an automatic post-merge review only when its frozen classification has more than 1,000 changed lines or 25 files, or at least two complexity flags and at least 400 changed lines. Path words alone no longer qualify. The Deep classifier is unchanged. Requires token_experiments. Shares the post_merge_review lane; an earlier splitting experiment holds this one. DEFAULT OFF: ships inert. Kill switch: turn off to restore the control policy at the next trigger or verdict apply.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    451,
    FeatureFlagSpec {
        name: POST_MERGE_SIZE_ELIGIBILITY_AB_SPLIT_FLAG,
        description: "On: treat half of PR families using a stable family/key hash. Off: treat every family. Has no effect while post_merge_size_eligibility is off. DEFAULT ON.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT_PRIORITY: u32 = 80;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment PRs get an automatic post-merge review only when large or complex by size; control PRs also qualify on path words alone.",
    key: POST_MERGE_SIZE_ELIGIBILITY_EXPERIMENT,
    lane: Some(ExperimentLane::PostMergeReview),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "post_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
