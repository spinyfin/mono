//! When an experiment's current split/all state took effect, read from the
//! persisted per-experiment effective-state transition records.

use crate::experiments::ExperimentState;
use crate::{
    ExperimentSpec, ExperimentStateRecord, FeatureFlagsStore, FlagStateRecord, PersistedExperimentState,
    TOKEN_EXPERIMENTS_FLAG,
};
use std::collections::HashMap;

/// When an experiment last switched to the state it is in now. Both times are
/// `None` when it is not running, or nothing was recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExperimentSwitchTime {
    /// Whether the experiment resolves to split or all right now.
    pub running: bool,
    /// Exact epoch seconds of the latest switch.
    pub switched_on: Option<i64>,
    /// Set instead of `switched_on` when the transition time was not observed:
    /// the state was in effect no later than this.
    pub switched_on_by: Option<i64>,
}

impl FeatureFlagsStore {
    /// Bootstrap older sidecars from all flags that can influence this state.
    /// Holder history may have been overwritten, so it supports only a bound.
    pub(crate) fn seed_experiment_history(
        &self,
        spec: &ExperimentSpec,
        state: PersistedExperimentState,
        records: &HashMap<String, FlagStateRecord>,
        now: i64,
    ) -> ExperimentStateRecord {
        let mut relevant = vec![spec];
        let mut index = 0;
        while index < relevant.len() {
            let current = relevant[index];
            for other in &self.experiments {
                let same_lane = current.lane.is_some() && current.lane == other.lane;
                let pair = crate::experiments::EXCLUSIVE_PAIRS.contains(&(other.key, current.key));
                if (same_lane || pair) && !relevant.iter().any(|entry| entry.key == other.key) {
                    relevant.push(other);
                }
            }
            index += 1;
        }
        let mut names = vec![TOKEN_EXPERIMENTS_FLAG.to_owned()];
        for entry in relevant {
            names.push(entry.key.to_owned());
            if entry.splits {
                names.push(format!("{}_ab_split", entry.key));
            }
            names.extend(entry.requires.iter().map(|name| (*name).to_owned()));
        }
        let latest = names
            .iter()
            .filter_map(|name| records.get(name))
            .map(|record| record.since_epoch_secs)
            .max()
            .unwrap_or(now);
        let exact = spec.lane.is_none()
            && !crate::experiments::EXCLUSIVE_PAIRS
                .iter()
                .any(|(_, held)| *held == spec.key)
            && names
                .iter()
                .filter_map(|name| records.get(name))
                .filter(|record| record.since_epoch_secs == latest)
                .all(|record| record.exact);
        ExperimentStateRecord {
            state,
            since_epoch_secs: latest,
            exact,
        }
    }

    /// The latest effective switch of `key` to its current split/all state.
    pub fn experiment_switch_time(&self, key: &str) -> ExperimentSwitchTime {
        let state = self.experiment_state(key);
        if !matches!(state, ExperimentState::Split | ExperimentState::All) {
            return ExperimentSwitchTime::default();
        }
        let persisted = PersistedExperimentState::from(state);
        let record = self
            .inner
            .lock()
            .expect("feature-flags lock poisoned")
            .experiment_state_since
            .get(key)
            .copied();
        match record {
            Some(record) if record.state == persisted => ExperimentSwitchTime {
                running: true,
                switched_on: record.exact.then_some(record.since_epoch_secs),
                switched_on_by: (!record.exact).then_some(record.since_epoch_secs),
            },
            _ => ExperimentSwitchTime {
                running: true,
                switched_on: None,
                switched_on_by: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::ExperimentSwitchTime;
    use crate::test_support::{experiment, flag};
    use crate::{ExperimentLane, FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG};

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
    fn flags_only_sidecars_preserve_upgrade_timing() {
        for lane in [None, Some(ExperimentLane::WorkerPrompt)] {
            for latest_exact in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("flags.toml");
                std::fs::write(&path, "alpha = true\n").unwrap();
                let store = FeatureFlagsStore::with_registries(
                    path,
                    vec![
                        flag(TOKEN_EXPERIMENTS_FLAG, true),
                        flag("alpha", false),
                        flag("alpha_ab_split", true),
                        flag("prerequisite", true),
                        flag("beta", false),
                        flag("beta_ab_split", true),
                        flag("unrelated", true),
                    ],
                    vec![
                        crate::ExperimentSpec {
                            requires: &["prerequisite"],
                            ..experiment("alpha", lane)
                        },
                        experiment("beta", lane),
                    ],
                )
                .with_clock(Arc::new(|| 1000));
                // This is the old sidecar format: no experiment table.
                let mut sidecar = String::new();
                for (name, enabled, since, exact) in [
                    (TOKEN_EXPERIMENTS_FLAG, true, 10, false),
                    ("alpha", true, 20, true),
                    ("alpha_ab_split", true, 30, true),
                    ("prerequisite", true, 40, latest_exact),
                    ("beta", false, 50, true),
                    ("beta_ab_split", true, 60, true),
                    ("unrelated", true, 900, true),
                ] {
                    sidecar.push_str(&format!(
                        "[flags.{name}]\nenabled = {enabled}\nsince_epoch_secs = {since}\nexact = {exact}\n"
                    ));
                }
                std::fs::write(store.state_path().unwrap(), sidecar).unwrap();
                store.load().unwrap();
                let exact = lane.is_none() && latest_exact;
                let expected = ExperimentSwitchTime {
                    running: true,
                    switched_on: exact.then_some(40),
                    switched_on_by: (!exact).then_some(if lane.is_some() { 60 } else { 40 }),
                };
                assert_eq!(store.experiment_switch_time("alpha"), expected);
                let persisted = std::fs::read_to_string(store.state_path().unwrap()).unwrap();
                assert!(persisted.contains("[experiments.alpha]"));
                store.load().unwrap();
                assert_eq!(store.experiment_switch_time("alpha"), expected);
            }
        }
    }

    #[test]
    fn flags_only_sidecar_includes_exclusive_holders_prerequisites() {
        use crate::{CODEX_REASONING_EFFORT_EXPERIMENT, REVIEW_FIX_SEVERITY_BAR_EXPERIMENT};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flags.toml");
        let store = FeatureFlagsStore::with_registries(
            path,
            vec![
                flag(TOKEN_EXPERIMENTS_FLAG, true),
                flag(CODEX_REASONING_EFFORT_EXPERIMENT, true),
                flag("codex_reasoning_effort_ab_split", true),
                flag("holder_prerequisite", false),
                flag(REVIEW_FIX_SEVERITY_BAR_EXPERIMENT, true),
                flag("review_fix_severity_bar_ab_split", true),
            ],
            vec![
                crate::ExperimentSpec {
                    requires: &["holder_prerequisite"],
                    ..experiment(CODEX_REASONING_EFFORT_EXPERIMENT, None)
                },
                experiment(REVIEW_FIX_SEVERITY_BAR_EXPERIMENT, None),
            ],
        )
        .with_clock(Arc::new(|| 1000));
        std::fs::write(store.path(), "").unwrap();
        let mut sidecar = String::new();
        for spec in store.flag_specs() {
            let since = if spec.name == "holder_prerequisite" { 200 } else { 100 };
            sidecar.push_str(&format!(
                "[flags.{}]\nenabled = {}\nsince_epoch_secs = {since}\nexact = true\n",
                spec.name, spec.default_enabled
            ));
        }
        std::fs::write(store.state_path().unwrap(), sidecar).unwrap();
        store.load().unwrap();
        assert_eq!(
            store.experiment_switch_time(REVIEW_FIX_SEVERITY_BAR_EXPERIMENT),
            ExperimentSwitchTime {
                running: true,
                switched_on: None,
                switched_on_by: Some(200),
            }
        );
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

    /// `alpha` outranks `beta` in one lane.
    fn lane_store(dir: &std::path::Path) -> (FeatureFlagsStore, Arc<AtomicI64>) {
        let now = Arc::new(AtomicI64::new(100));
        let clock = now.clone();
        let lane = Some(ExperimentLane::WorkerPrompt);
        let store = FeatureFlagsStore::with_registries(
            dir.join("flags.toml"),
            vec![
                flag(TOKEN_EXPERIMENTS_FLAG, true),
                flag("alpha", false),
                flag("alpha_ab_split", true),
                flag("beta", false),
                flag("beta_ab_split", true),
            ],
            vec![experiment("alpha", lane), experiment("beta", lane)],
        )
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        store.load().unwrap();
        (store, now)
    }

    #[test]
    fn toggling_a_blocker_that_never_held_the_experiment_keeps_its_switch_time() {
        for split in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (store, now) = lane_store(dir.path());
            now.store(200, Ordering::SeqCst);
            store.set("beta_ab_split", split).unwrap();
            store.set("beta", true).unwrap();

            now.store(300, Ordering::SeqCst);
            store.set("alpha_ab_split", false).unwrap();
            now.store(400, Ordering::SeqCst);
            store.set("alpha_ab_split", true).unwrap();
            store.set("alpha_ab_split", false).unwrap();

            assert_eq!(
                store.experiment_switch_time("beta").switched_on,
                Some(200),
                "split={split}"
            );
        }
    }

    #[test]
    fn releasing_a_held_experiment_moves_its_switch_time() {
        for release in ["alpha", "alpha_ab_split"] {
            let dir = tempfile::tempdir().unwrap();
            let (store, now) = lane_store(dir.path());
            now.store(200, Ordering::SeqCst);
            store.set("alpha", true).unwrap();
            store.set("beta", true).unwrap();
            assert_eq!(store.experiment_switch_time("beta"), ExperimentSwitchTime::default());

            now.store(300, Ordering::SeqCst);
            store.set(release, false).unwrap();
            assert_eq!(store.experiment_switch_time("beta").switched_on, Some(300), "{release}");

            // A later toggle of the released blocker changes nothing.
            now.store(400, Ordering::SeqCst);
            let other = if release == "alpha" { "alpha_ab_split" } else { "alpha" };
            store.set(other, false).unwrap();
            assert_eq!(store.experiment_switch_time("beta").switched_on, Some(300), "{release}");
        }
    }

    #[test]
    fn overwriting_a_former_blockers_flags_preserves_the_released_experiments_switch_time() {
        let dir = tempfile::tempdir().unwrap();
        let (store, now) = lane_store(dir.path());

        // alpha holds beta while splitting; beta is enabled at t=200 (held).
        now.store(200, Ordering::SeqCst);
        store.set("alpha", true).unwrap();
        store.set("beta", true).unwrap();
        assert_eq!(store.experiment_switch_time("beta"), ExperimentSwitchTime::default());

        // alpha is turned off at t=300, releasing beta into Split.
        now.store(300, Ordering::SeqCst);
        store.set("alpha", false).unwrap();
        assert_eq!(
            store.experiment_switch_time("beta"),
            ExperimentSwitchTime {
                running: true,
                switched_on: Some(300),
                switched_on_by: None,
            }
        );

        // alpha_ab_split is turned off at t=400, then alpha is turned back on
        // at t=500 in All (which does not hold beta), overwriting alpha's t=300
        // flag record. beta's switch time must stay at t=300, including after reload.
        now.store(400, Ordering::SeqCst);
        store.set("alpha_ab_split", false).unwrap();
        now.store(500, Ordering::SeqCst);
        store.set("alpha", true).unwrap();

        let expected = ExperimentSwitchTime {
            running: true,
            switched_on: Some(300),
            switched_on_by: None,
        };
        assert_eq!(store.experiment_switch_time("beta"), expected);

        let reloaded = store.with_path(dir.path().join("flags.toml"));
        reloaded.load().unwrap();
        assert_eq!(reloaded.experiment_switch_time("beta"), expected);
    }
}
