use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Key of the experiment that runs treated families' Claude post-merge review
/// members on Sonnet instead of Opus, keeping `medium` effort and embedded diff.
pub const POST_MERGE_REVIEW_SONNET_EXPERIMENT: &str = "post_merge_review_sonnet";

/// Splits [`POST_MERGE_REVIEW_SONNET_EXPERIMENT`] between half of families and all.
pub const POST_MERGE_REVIEW_SONNET_AB_SPLIT_FLAG: &str = "post_merge_review_sonnet_ab_split";

pub const RANK: u32 = 280;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: POST_MERGE_REVIEW_SONNET_EXPERIMENT,
    description: "Experiment `post_merge_review_sonnet` (lane `post_merge_review`). Post-merge review members on the Claude driver resolve to Sonnet instead of Opus, keeping `medium` effort, embedded diff, and every other setting unchanged. Control keeps Opus at `medium` effort. Supervisors, pre-merge reviews, and non-Claude reviewer members are unaffected. Which families are treated is decided by `post_merge_review_sonnet_ab_split`, and every launch records its family's arm so the arms can be compared in `boss cost experiment post_merge_review_sonnet` and the Token Usage window. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next post-merge review launch (including a retry) resolves to Opus; a reviewer already running keeps the model it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    290,
    FeatureFlagSpec {
        name: POST_MERGE_REVIEW_SONNET_AB_SPLIT_FLAG,
        description: "Run `post_merge_review_sonnet` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `post_merge_review_sonnet` is off. DEFAULT ON, so switching `post_merge_review_sonnet` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 90;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: POST_MERGE_REVIEW_SONNET_EXPERIMENT,
    lane: Some(ExperimentLane::PostMergeReview),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "post_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ExperimentArm, ExperimentState, FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG, ab_split_flag_name, experiment_spec,
    };

    #[test]
    fn post_merge_review_sonnet_ships_inert_splits_and_stops_cleanly() {
        let spec = experiment_spec(POST_MERGE_REVIEW_SONNET_EXPERIMENT).expect("registered");
        assert_eq!(spec.lane, Some(ExperimentLane::PostMergeReview));
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), POST_MERGE_REVIEW_SONNET_AB_SPLIT_FLAG);
        assert_eq!(spec.focus.primary_stage, "post_merge_review");
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::All);
        assert_eq!(spec.focus.guardrail, Some(GuardrailSample::QualifyingRuns));
        assert_eq!(spec.focus.qualification_source, QualificationSource::PrimaryStage);
        assert_eq!(spec.focus.run_predicate, None);

        let tmp = tempfile::tempdir().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
        store.load().unwrap();

        // Ships inert by default.
        assert_eq!(
            store.experiment_state(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 0)
                .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            None
        );

        // Enabling starts a 50/50 split because _ab_split defaults on.
        store.set(POST_MERGE_REVIEW_SONNET_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_driver("claude", |_| 49)
                .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_driver("claude", |_| 50)
                .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            Some(ExperimentArm::Control)
        );
        // Families authored on other token-billed drivers still enrol because post-merge review runs on Claude.
        for driver in ["codex", "grok", "agy", "agy-3p"] {
            assert_eq!(
                store
                    .resolve_experiment_arms_for_driver(driver, |_| 10)
                    .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
                Some(ExperimentArm::Treatment),
                "{driver}"
            );
        }
        assert_eq!(
            store
                .resolve_experiment_arms_for_driver("kiro", |_| panic!("kiro must not draw"))
                .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );

        // Turning off _ab_split treats every family.
        store.set(POST_MERGE_REVIEW_SONNET_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            ExperimentState::All
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 99)
                .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );

        // Master switch stops the experiment immediately.
        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 0)
                .get(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            None
        );

        // Re-enabling master switch and disabling the experiment flag stops it too.
        store.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        store.set(POST_MERGE_REVIEW_SONNET_EXPERIMENT, false).unwrap();
        assert_eq!(
            store.experiment_state(POST_MERGE_REVIEW_SONNET_EXPERIMENT),
            ExperimentState::Off
        );
    }
}
