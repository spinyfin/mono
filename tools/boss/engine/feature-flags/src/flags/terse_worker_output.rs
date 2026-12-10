/// Key of the first terse worker output experiment, which put the directive
/// in the worker prompt body. Retired in favour of
/// [`TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT`]: a placement change is a new
/// key, so runs under the two placements never mix in one report. It holds no
/// lane and has no flags; its recorded arms still read through
/// `boss cost experiment terse_worker_output`.
pub const TERSE_WORKER_OUTPUT_EXPERIMENT: &str = "terse_worker_output";

/// Historical key of the instruction-channel experiment, dropped after its
/// failure outcome on 2026-12-05. No flags or lane remain; recorded arms still read.
pub const TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT: &str = "terse_worker_output_instructions";

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn both_terse_experiments_are_retired_and_stale_flags_are_inert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feature-flags.toml");
        std::fs::write(&path, "terse_worker_output = true\nterse_worker_output_ab_split = true\nterse_worker_output_instructions = true\nterse_worker_output_instructions_ab_split = true\n").unwrap();
        let store = FeatureFlagsStore::new(path);
        store.load().unwrap();
        for key in [
            TERSE_WORKER_OUTPUT_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
        ] {
            assert!(is_retired_experiment(key));
            assert!(!EXPERIMENTS.iter().any(|spec| spec.key == key));
            for flag in [key.to_owned(), ab_split_flag_name(key)] {
                assert!(store.get(&flag).is_none());
                assert!(!store.is_enabled(&flag));
                assert!(store.set(&flag, true).is_err());
            }
            assert_eq!(experiment_state(&EXPERIMENTS, key, &|_| true), ExperimentState::Off);
            let mut recorded: ExperimentArmSet = [(key, ExperimentArm::Treatment)].into_iter().collect();
            store.stop_experiments_not_running(&mut recorded);
            assert_eq!(recorded.get(key), Some(ExperimentArm::Stopped));
            assert!(!store.is_experiment_treated(key, 0));
            assert_eq!(store.resolve_experiment_arms(|_| 10).get(key), None);
        }
        let old = retired_experiment(TERSE_WORKER_OUTPUT_EXPERIMENT).unwrap();
        assert_eq!(old.successor, Some(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT));
        assert_eq!(old.outcome, RetiredExperimentOutcome::Restarted);
        let instructions = retired_experiment(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT).unwrap();
        assert_eq!(instructions.outcome, RetiredExperimentOutcome::Dropped);
        assert_eq!(instructions.successor, None);
        for retired in RETIRED_EXPERIMENTS {
            if let Some(successor) = retired.successor {
                assert!(EXPERIMENTS.iter().any(|spec| spec.key == successor) || is_retired_experiment(successor));
            }
        }
    }
}
