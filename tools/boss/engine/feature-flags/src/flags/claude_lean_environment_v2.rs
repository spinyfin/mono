/// Historical key of the Claude-only lean-environment restart, dropped on
/// 2026-12-22 after no clear token savings. No flags or lane remain; recorded
/// arms still read through `boss cost experiment claude_lean_environment_v2`.
pub const CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT: &str = "claude_lean_environment_v2";

/// Historical split companion of [`CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT`].
/// Stale persisted entries are ignored and cannot reactivate the experiment.
pub const CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG: &str = "claude_lean_environment_v2_ab_split";

#[cfg(test)]
mod tests {
    use crate::experiments::RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
    use crate::*;

    #[test]
    fn claude_lean_environment_v2_is_retired_and_stale_flags_are_inert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feature-flags.toml");
        std::fs::write(
            &path,
            "claude_lean_environment_v2 = true\nclaude_lean_environment_v2_ab_split = true\n",
        )
        .unwrap();
        let store = FeatureFlagsStore::new(path);
        store.load().unwrap();
        let key = CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
        assert!(is_retired_experiment(key));
        assert!(!EXPERIMENTS.iter().any(|spec| spec.key == key));
        for flag in [key, CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG] {
            assert!(store.get(flag).is_none());
            assert!(!store.is_enabled(flag));
            assert!(store.set(flag, true).is_err());
        }
        assert_eq!(experiment_state(&EXPERIMENTS, key, &|_| true), ExperimentState::Off);
        assert!(
            list_experiments(&EXPERIMENTS, &|_| true)
                .iter()
                .all(|listing| listing.spec.key != key)
        );
        let mut recorded: ExperimentArmSet = [(key, ExperimentArm::Treatment)].into_iter().collect();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(recorded.get(key), Some(ExperimentArm::Treatment));
        assert!(!store.is_experiment_treated(key, 0));
        assert_eq!(store.resolve_experiment_arms(|_| 10).get(key), None);
        let retired = retired_experiment(key).unwrap();
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Dropped);
        assert_eq!(retired.on, "2026-12-22");
        assert_eq!(retired.successor, None);
        assert_eq!(retired.applicable_drivers, ApplicableDrivers::Only(&["claude"]));
        let old = retired_experiment(RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT).unwrap();
        assert_eq!(old.outcome, RetiredExperimentOutcome::Restarted);
        assert_eq!(old.successor, Some(key));
    }
}
