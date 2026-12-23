use crate::flags::RANGED_READS_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 200;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    }),
    key: RANGED_READS_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::Only(&["claude"]),
    on: "2026-12-23",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};

#[cfg(test)]
mod tests {
    use crate::flags::{RANGED_READS_AB_SPLIT_FLAG, RANGED_READS_EXPERIMENT};
    use crate::*;

    #[test]
    fn dropped_ranged_reads_keeps_historical_arms_and_ignores_stale_flags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feature-flags.toml");
        let key = RANGED_READS_EXPERIMENT;
        std::fs::write(
            &path,
            "token_experiments = true\nranged_reads = true\nranged_reads_ab_split = false\n",
        )
        .unwrap();
        let store = FeatureFlagsStore::new(path);
        store.load().unwrap();

        assert!(experiment_spec(key).is_none());
        let retired = retired_experiment(key).unwrap();
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Dropped);
        assert_eq!(retired.on, "2026-12-23");
        assert_eq!(
            experiment_reporting_focus(key).unwrap().qualification_source,
            QualificationSource::PrimaryStage
        );

        for flag in [key, RANGED_READS_AB_SPLIT_FLAG] {
            assert!(store.get(flag).is_none(), "{flag}");
            assert!(store.set(flag, true).is_err(), "{flag}");
        }
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
        assert!(store.resolve_experiment_arms(|_| 0).get(key).is_none());

        for arm in [ExperimentArm::Treatment, ExperimentArm::Control] {
            let mut recorded: ExperimentArmSet = [(key, arm)].into_iter().collect();
            store.stop_experiments_not_running(&mut recorded);
            assert_eq!(recorded.get(key), Some(arm));
            assert_eq!(ExperimentArmSet::decode(&recorded.encode()).unwrap(), recorded);
        }
    }
}
