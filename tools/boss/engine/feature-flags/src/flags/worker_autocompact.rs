// Regression coverage for the retired `worker_autocompact` experiment.

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn a_stored_retired_key_keeps_its_arm() {
        let mut set: ExperimentArmSet = [(WORKER_AUTOCOMPACT_EXPERIMENT, ExperimentArm::Control)]
            .into_iter()
            .collect();
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
        store.stop_experiments_not_running(&mut set);
        assert_eq!(set.get(WORKER_AUTOCOMPACT_EXPERIMENT), Some(ExperimentArm::Control));
    }

    #[test]
    fn worker_autocompact_is_retired_as_adopted() {
        assert!(
            EXPERIMENT_REGISTRY
                .iter()
                .all(|spec| spec.key != WORKER_AUTOCOMPACT_EXPERIMENT),
            "worker_autocompact must not remain in the live registry"
        );
        let retired = retired_experiment(WORKER_AUTOCOMPACT_EXPERIMENT).expect("retired");
        assert_eq!(retired.on, "2026-12-01");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted);
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, WORKER_AUTOCOMPACT_EXPERIMENT, &|_| true),
            ExperimentState::Off
        );
        let resolved = resolve_arms(&EXPERIMENT_REGISTRY, &|_| true, &|_| 0);
        assert!(!resolved.is_treated(WORKER_AUTOCOMPACT_EXPERIMENT));
        assert_eq!(resolved.get(WORKER_AUTOCOMPACT_EXPERIMENT), None);
    }
}
