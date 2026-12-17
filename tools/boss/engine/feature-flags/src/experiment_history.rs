//! When an experiment's current split/all state took effect, read from the
//! per-flag state-since records.

use crate::experiments::{EXCLUSIVE_PAIRS, ExperimentSpec, ExperimentState, ab_split_flag_name};
use crate::{FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG};

/// When an experiment last switched to the state it is in now. Both times are
/// `None` when it is not running, or nothing was recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExperimentSwitchTime {
    /// Whether the experiment resolves to split or all right now.
    pub running: bool,
    /// Exact epoch seconds of the latest switch.
    pub switched_on: Option<i64>,
    /// Set instead of `switched_on` when some governing flag's change time was
    /// not observed: the state was in effect no later than this.
    pub switched_on_by: Option<i64>,
}

/// The flags whose values decide `spec`'s state.
fn governing_flags(spec: &ExperimentSpec) -> Vec<String> {
    let mut names = vec![TOKEN_EXPERIMENTS_FLAG.to_owned(), spec.key.to_owned()];
    if spec.splits {
        names.push(ab_split_flag_name(spec.key));
    }
    names.extend(spec.requires.iter().map(|flag| (*flag).to_owned()));
    names
}

impl FeatureFlagsStore {
    /// The latest effective switch of `key` to its current split/all state.
    pub fn experiment_switch_time(&self, key: &str) -> ExperimentSwitchTime {
        let state = self.experiment_state(key);
        let Some(spec) = self.experiment_specs().iter().find(|spec| spec.key == key) else {
            return ExperimentSwitchTime::default();
        };
        if !matches!(state, ExperimentState::Split | ExperimentState::All) {
            return ExperimentSwitchTime::default();
        }
        // Experiments that can hold this one back: turning one of them off can
        // be what put the current state into effect.
        let blockers: Vec<String> = self
            .experiment_specs()
            .iter()
            .take_while(|other| other.key != key)
            .filter(|other| spec.lane.is_some() && other.lane == spec.lane)
            .chain(self.experiment_specs().iter().filter(|other| {
                EXCLUSIVE_PAIRS
                    .iter()
                    .any(|(holder, held)| *holder == other.key && *held == key)
            }))
            .flat_map(|other| [other.key.to_owned(), ab_split_flag_name(other.key)])
            .collect();

        let records = self
            .inner
            .lock()
            .expect("feature-flags lock poisoned")
            .state_since
            .clone();
        let governing = governing_flags(spec);
        // Only observed switch-offs of a blocker count: a blocker that was
        // simply first seen off says nothing about when it stopped holding.
        let released = blockers
            .iter()
            .filter_map(|name| records.get(name))
            .filter(|record| record.exact && !record.enabled);
        let relevant: Vec<_> = governing
            .iter()
            .filter_map(|name| records.get(name))
            .chain(released)
            .collect();
        let latest = relevant.iter().map(|record| record.since_epoch_secs).max();
        let latest_is_exact = relevant
            .iter()
            .any(|record| record.exact && Some(record.since_epoch_secs) == latest);
        ExperimentSwitchTime {
            running: true,
            switched_on: latest.filter(|_| latest_is_exact),
            switched_on_by: latest.filter(|_| !latest_is_exact),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::ExperimentSwitchTime;
    use crate::test_support::{experiment, flag};
    use crate::{FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG};

    fn store(dir: &std::path::Path) -> (FeatureFlagsStore, Arc<AtomicI64>) {
        let now = Arc::new(AtomicI64::new(100));
        let clock = now.clone();
        let store = FeatureFlagsStore::with_registries(
            dir.join("flags.toml"),
            vec![
                flag(TOKEN_EXPERIMENTS_FLAG, true),
                flag("alpha", false),
                flag("alpha_ab_split", true),
            ],
            vec![experiment("alpha", None)],
        )
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        store.load().unwrap();
        (store, now)
    }

    #[test]
    fn a_switch_reports_the_time_of_the_latest_state_change() {
        let dir = tempfile::tempdir().unwrap();
        let (store, now) = store(dir.path());
        assert_eq!(store.experiment_switch_time("alpha"), ExperimentSwitchTime::default());

        now.store(200, Ordering::SeqCst);
        store.set("alpha", true).unwrap();
        assert_eq!(store.experiment_switch_time("alpha").switched_on, Some(200));

        // Split to all is a new state, so it moves the switch time.
        now.store(300, Ordering::SeqCst);
        store.set("alpha_ab_split", false).unwrap();
        assert_eq!(store.experiment_switch_time("alpha").switched_on, Some(300));

        store.set("alpha", false).unwrap();
        assert_eq!(store.experiment_switch_time("alpha"), ExperimentSwitchTime::default());
    }

    #[test]
    fn an_unobserved_switch_is_a_bound_rather_than_a_date() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("flags.toml"), "alpha = true\n").unwrap();
        let (store, _) = store(dir.path());

        let time = store.experiment_switch_time("alpha");
        assert!(time.running);
        assert_eq!(time.switched_on, None);
        assert_eq!(time.switched_on_by, Some(100));
    }
}
