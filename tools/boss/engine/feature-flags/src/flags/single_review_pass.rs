use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Stable key for the single pre-merge review pass experiment.
pub const SINGLE_REVIEW_PASS_EXPERIMENT: &str = "single_review_pass";
/// Split this experiment between half of families and all families.
pub const SINGLE_REVIEW_PASS_AB_SPLIT_FLAG: &str = "single_review_pass_ab_split";

pub const RANK: u32 = 500;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SINGLE_REVIEW_PASS_EXPERIMENT,
    description: "Experiment single_review_pass: a PR family gets one automated pre-merge review pass. The head its review-fix revision publishes is not reviewed again automatically, and the PR proceeds on CI and the owner's merge. Other later code changes, manual reviews, the merge-intent delta review and post-merge review are unchanged. Requires token_experiments; occupies pre_merge_review. Held while codex_reasoning_effort or review_fix_severity_bar is splitting. DEFAULT OFF: ships inert. Kill switch: turn off to restore multi-round review.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    501,
    FeatureFlagSpec {
        name: SINGLE_REVIEW_PASS_AB_SPLIT_FLAG,
        description: "On: treat half of PR families using a stable family/key hash. Off: treat every family. Has no effect while single_review_pass is off. DEFAULT ON.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
/// Just behind `review_fix_severity_bar`, so the severity bar keeps the lane until it concludes or
/// is stopped.
pub const EXPERIMENT_PRIORITY: u32 = 136;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment gives a PR family one automated pre-merge review pass and does not automatically re-review the head its review-fix revision publishes; control keeps multi-round review.",
    key: SINGLE_REVIEW_PASS_EXPERIMENT,
    lane: Some(ExperimentLane::PreMergeReview),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "review_finding_revision",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn single_review_pass_is_inert_until_enabled() {
        let (_tmp, flags) = crate::tests::store();
        let key = SINGLE_REVIEW_PASS_EXPERIMENT;
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        assert!(!flags.is_experiment_treated(key, 0));
        flags.set(key, true).unwrap();
        assert!(flags.is_experiment_treated(key, 0));
        assert!(!flags.is_experiment_treated(key, 99));
        flags.set(SINGLE_REVIEW_PASS_AB_SPLIT_FLAG, false).unwrap();
        assert!(flags.is_experiment_treated(key, 99));
        flags.set("token_experiments", false).unwrap();
        assert!(!flags.is_experiment_treated(key, 0));
    }

    #[test]
    fn single_review_pass_waits_for_the_severity_bar_and_codex_reasoning_effort() {
        let (_tmp, flags) = crate::tests::store();
        let key = SINGLE_REVIEW_PASS_EXPERIMENT;
        flags.set(key, true).unwrap();

        for holder in [REVIEW_FIX_SEVERITY_BAR_EXPERIMENT, CODEX_REASONING_EFFORT_EXPERIMENT] {
            flags.set(holder, true).unwrap();
            assert_eq!(flags.experiment_state(holder), ExperimentState::Split);
            assert_eq!(flags.experiment_state(key), ExperimentState::Held { holder });
            assert!(!flags.is_experiment_treated(key, 0));
            flags.set(holder, false).unwrap();
            assert_eq!(flags.experiment_state(key), ExperimentState::Split);
        }
    }
}
