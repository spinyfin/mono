// Regression coverage for the retired `batched_search` experiment.

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn batched_search_is_retired_and_does_not_hold_worker_prompt() {
        assert_eq!(ExperimentLane::WorkerPrompt.as_str(), "worker_prompt");
        let holders: Vec<&str> = EXPERIMENT_REGISTRY
            .iter()
            .filter(|spec| spec.lane == Some(ExperimentLane::WorkerPrompt))
            .map(|spec| spec.key)
            .collect();
        assert_eq!(
            holders,
            [
                BLOCKING_WAITS_EXPERIMENT,
                TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
                CI_AS_BUILD_EXPERIMENT,
                CI_FIX_DETAILED_BRIEF_EXPERIMENT,
                crate::flags::ci_as_checkleft::KEY,
                SLIM_WORKER_BRIEF_EXPERIMENT,
                "containing_project_slim"
            ]
        );
        assert!(
            !EXPERIMENT_REGISTRY
                .iter()
                .any(|spec| spec.key == BATCHED_SEARCH_EXPERIMENT),
            "batched_search must not remain registered"
        );
        assert!(is_retired_experiment(BATCHED_SEARCH_EXPERIMENT));
        let retired = retired_experiment(BATCHED_SEARCH_EXPERIMENT).expect("retired");
        assert_eq!(retired.on, "2026-12-01");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Dropped);
        assert_eq!(retired.successor, None);
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, BATCHED_SEARCH_EXPERIMENT, &|_| true),
            ExperimentState::Off
        );
        assert!(
            list_experiments(&EXPERIMENT_REGISTRY, &|_| true)
                .iter()
                .all(|listing| listing.spec.key != BATCHED_SEARCH_EXPERIMENT)
        );
    }

    #[test]
    fn a_retired_recorded_arm_keeps_its_arm() {
        let (_tmp, store) = store();
        let mut recorded: ExperimentArmSet = [(BATCHED_SEARCH_EXPERIMENT, ExperimentArm::Treatment)]
            .into_iter()
            .collect();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(recorded.get(BATCHED_SEARCH_EXPERIMENT), Some(ExperimentArm::Treatment));
        assert!(!store.is_experiment_treated(BATCHED_SEARCH_EXPERIMENT, 0));
    }
}
