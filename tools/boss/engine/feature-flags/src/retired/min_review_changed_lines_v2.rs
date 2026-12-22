use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 180;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "pre_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    }),
    key: "min_review_changed_lines_v2",
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-22",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn dropped_interdiff_experiment_preserves_history_and_rejects_stale_flags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feature-flags.toml");
        let key = "min_review_changed_lines_v2";
        std::fs::write(
            &path,
            "token_experiments = true\nmin_review_changed_lines_v2 = true\nmin_review_changed_lines_v2_ab_split = false\n",
        )
        .unwrap();
        let store = FeatureFlagsStore::new(path);
        store.load().unwrap();

        assert!(experiment_spec(key).is_none());
        let retired = retired_experiment(key).unwrap();
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Dropped);
        assert_eq!(retired.on, "2026-12-22");
        assert_eq!(retired.successor, None);
        assert_eq!(
            experiment_reporting_focus(key).unwrap().primary_stage,
            "pre_merge_review"
        );

        assert!(store.get(key).is_none());
        assert!(store.get(&ab_split_flag_name(key)).is_none());
        assert!(!store.is_enabled(key));
        assert!(store.set(key, true).is_err());
        assert!(store.set(&ab_split_flag_name(key), false).is_err());
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
        assert!(store.resolve_experiment_arms(|_| 0).get(key).is_none());

        for arm in [ExperimentArm::Treatment, ExperimentArm::Control] {
            let mut recorded = [(key, arm)].into_iter().collect();
            store.stop_experiments_not_running(&mut recorded);
            assert_eq!(recorded.get(key), Some(arm));
            assert_eq!(ExperimentArmSet::decode(&recorded.encode()).unwrap(), recorded);
        }

        // Retired key no longer holds the pre_merge_review lane.
        store.set(REVIEW_FIX_SEVERITY_BAR_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(REVIEW_FIX_SEVERITY_BAR_EXPERIMENT),
            ExperimentState::Split
        );
    }
}
