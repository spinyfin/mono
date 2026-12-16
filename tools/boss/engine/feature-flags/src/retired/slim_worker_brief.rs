use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome, SLIM_WORKER_BRIEF_EXPERIMENT,
};

pub const ORDER: u32 = 130;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    key: SLIM_WORKER_BRIEF_EXPERIMENT,
    on: "2026-12-15",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
    applicable_drivers: ApplicableDrivers::All,
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    }),
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn adopted_brief_preserves_recorded_arms_without_enrolling_new_launches() {
        let (_tmp, store) = store();
        for name in [SLIM_WORKER_BRIEF_EXPERIMENT, "slim_worker_brief_ab_split"] {
            assert!(store.set(name, true).is_err(), "{name} must be retired");
        }
        store.set("token_experiments", false).unwrap();
        for arm in ExperimentArm::ALL {
            let mut recorded: ExperimentArmSet = [(SLIM_WORKER_BRIEF_EXPERIMENT, *arm)].into_iter().collect();
            store.stop_experiments_not_running(&mut recorded);
            assert_eq!(recorded.get(SLIM_WORKER_BRIEF_EXPERIMENT), Some(*arm));
        }
        store.set("token_experiments", true).unwrap();
        assert!(
            store
                .resolve_experiment_arms(|_| 0)
                .get(SLIM_WORKER_BRIEF_EXPERIMENT)
                .is_none()
        );
        let retired = retired_experiment(SLIM_WORKER_BRIEF_EXPERIMENT).unwrap();
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted);
        assert_eq!(retired.on, "2026-12-15");
        assert_eq!(
            experiment_reporting_focus(SLIM_WORKER_BRIEF_EXPERIMENT)
                .unwrap()
                .primary_stage,
            "filed_work"
        );
        store
            .set(crate::flags::CONTAINING_PROJECT_SLIM_EXPERIMENT, true)
            .unwrap();
        assert_eq!(
            store.experiment_state(crate::flags::CONTAINING_PROJECT_SLIM_EXPERIMENT),
            ExperimentState::Split
        );
    }
}
