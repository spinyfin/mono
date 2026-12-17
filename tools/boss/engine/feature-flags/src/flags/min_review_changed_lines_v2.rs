use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Stable key for this re-review interdiff experiment.
pub const MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT: &str = "min_review_changed_lines_v2";
/// Split this experiment between half of families and all families.
pub const MIN_REVIEW_CHANGED_LINES_V2_AB_SPLIT_FLAG: &str = "min_review_changed_lines_v2_ab_split";

/// Fixed treatment threshold for the lifetime of this experiment key.
pub const MIN_REVIEW_CHANGED_LINES_V2_THRESHOLD: u64 = 20;

pub const RANK: u32 = 480;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT,
    description: "Experiment min_review_changed_lines_v2: skip automatic re-reviews when the per-file multiset symmetric difference of added and removed lines between the last reviewed and current PR patches is under 20 lines. Each patch is relative to its merge-base with the PR base branch, so pure rebases count as zero. First reviews are never skipped; incomplete measurements run the review. Requires token_experiments; occupies pre_merge_review. DEFAULT OFF: ships inert. Kill switch: turn off to restore the compare-API count and BOSS_MIN_REVIEW_CHANGED_LINES.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    481,
    FeatureFlagSpec {
        name: MIN_REVIEW_CHANGED_LINES_V2_AB_SPLIT_FLAG,
        description: "On: treat half of PR families using a stable family/key hash. Off: treat every family. Has no effect while min_review_changed_lines_v2 is off. DEFAULT ON.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT_PRIORITY: u32 = 130;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment PRs skip an automatic re-review when fewer than 20 patch lines changed since the last review; control PRs keep the previous line-count threshold.",
    key: MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT,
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

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn interdiff_experiment_is_inert_until_enabled_and_can_be_stopped() {
        let (_tmp, flags) = crate::tests::store();
        let key = MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT;
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        assert!(flags.is_enabled(MIN_REVIEW_CHANGED_LINES_V2_AB_SPLIT_FLAG));
        flags.set(key, true).unwrap();
        assert!(flags.resolve_experiment_arms(|_| 0).is_treated(key));
        assert!(!flags.resolve_experiment_arms(|_| 99).is_treated(key));
        flags.set(MIN_REVIEW_CHANGED_LINES_V2_AB_SPLIT_FLAG, false).unwrap();
        assert!(flags.resolve_experiment_arms(|_| 99).is_treated(key));
        flags.set("token_experiments", false).unwrap();
        assert!(!flags.resolve_experiment_arms(|_| 0).is_treated(key));
        flags.set("token_experiments", true).unwrap();
        flags.set(key, false).unwrap();
        assert!(!flags.resolve_experiment_arms(|_| 0).is_treated(key));
        assert!(flags.get("min_review_changed_lines").is_none());
    }
}
