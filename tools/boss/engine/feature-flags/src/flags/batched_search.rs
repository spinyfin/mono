// Regression coverage for the retired `batched_search` experiment.

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn batched_search_is_retired_and_does_not_hold_worker_prompt() {
        assert_eq!(ExperimentLane::WorkerPrompt.as_str(), "worker_prompt");
        let mut visited = 0;
        for spec in EXPERIMENT_REGISTRY
            .iter()
            .filter(|spec| spec.lane == Some(ExperimentLane::WorkerPrompt))
        {
            visited += 1;
            // Stale enabled settings for the retired experiment must not hold
            // the lane when a registered experiment is enabled on its own.
            let enabled = |name: &str| {
                name == TOKEN_EXPERIMENTS_FLAG
                    || name == spec.key
                    || name == ab_split_flag_name(spec.key)
                    || name == BATCHED_SEARCH_EXPERIMENT
                    || name == ab_split_flag_name(BATCHED_SEARCH_EXPERIMENT)
                    || spec.requires.contains(&name)
            };
            assert!(
                experiment_state(&EXPERIMENT_REGISTRY, spec.key, &enabled).is_running(),
                "retired settings must not block {}",
                spec.key
            );
        }
        assert!(
            visited > 0,
            "at least one prompt experiment must exercise lane behavior"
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
