use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Stable key for the pre-merge revision severity bar experiment.
pub const REVIEW_FIX_SEVERITY_BAR_EXPERIMENT: &str = "review_fix_severity_bar";
/// Split this experiment between half of families and all families.
pub const REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG: &str = "review_fix_severity_bar_ab_split";

pub const RANK: u32 = 490;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_FIX_SEVERITY_BAR_EXPERIMENT,
    description: "Experiment review_fix_severity_bar: an automatic pre-merge review mints a review-fix revision only for a high or critical finding. Low and medium findings, including regression, duplication, deferred scope and agent-isms, are posted as one non-blocking PR comment. Manual and post-merge reviews are unchanged. Requires token_experiments; occupies pre_merge_review. Held while codex_reasoning_effort is splitting. DEFAULT OFF: ships inert. Kill switch: turn off to restore the medium-or-above bar for those four categories.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    491,
    FeatureFlagSpec {
        name: REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG,
        description: "On: treat half of PR families using a stable family/key hash. Off: treat every family. Has no effect while review_fix_severity_bar is off. DEFAULT ON.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
/// Behind `min_review_changed_lines_v2`, so switching this on does not take the lane from a split
/// that is already running.
pub const EXPERIMENT_PRIORITY: u32 = 135;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment pre-merge reviews create a fix revision only for high or critical findings; control reviews also do so for some medium findings.",
    key: REVIEW_FIX_SEVERITY_BAR_EXPERIMENT,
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
    fn severity_bar_is_held_while_codex_reasoning_effort_splits() {
        let (_tmp, flags) = crate::tests::store();
        let key = REVIEW_FIX_SEVERITY_BAR_EXPERIMENT;
        let codex = CODEX_REASONING_EFFORT_EXPERIMENT;
        flags.set(key, true).unwrap();
        flags.set(codex, true).unwrap();
        assert_eq!(flags.experiment_state(codex), ExperimentState::Split);
        assert_eq!(flags.experiment_state(key), ExperimentState::Held { holder: codex });
        assert!(!flags.is_experiment_treated(key, 0));
        let arms = flags.resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 0);
        assert_eq!(arms.get(codex), Some(ExperimentArm::Treatment));
        assert_eq!(arms.get(key), None);

        // The exclusion is for this pair only: the other lane experiment still splits.
        flags.set(MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT, true).unwrap();
        assert_eq!(
            flags.experiment_state(MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT),
            ExperimentState::Split
        );
        flags.set(MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT, false).unwrap();

        // Treating every family mixes nothing, so it does not hold.
        flags.set(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(flags.experiment_state(key), ExperimentState::Split);
    }

    #[test]
    fn severity_bar_experiment_is_inert_until_enabled_and_shares_the_pre_merge_lane() {
        let (_tmp, flags) = crate::tests::store();
        let key = REVIEW_FIX_SEVERITY_BAR_EXPERIMENT;
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        assert!(!flags.is_experiment_treated(key, 0));
        flags.set(key, true).unwrap();
        assert!(flags.is_experiment_treated(key, 0));
        assert!(!flags.is_experiment_treated(key, 99));
        flags.set(REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG, false).unwrap();
        assert!(flags.is_experiment_treated(key, 99));
        flags.set(REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG, true).unwrap();

        // Another split in the lane holds this one off.
        flags.set(MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT, true).unwrap();
        assert!(!flags.is_experiment_treated(key, 0));
        flags.set(MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT, false).unwrap();

        flags.set("token_experiments", false).unwrap();
        assert!(!flags.is_experiment_treated(key, 0));
    }
}
