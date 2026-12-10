//! Test shorthand for the arms a PR family that holds none yet is assigned.
//!
//! Compiled for tests only. Production code resolves a family's arms through
//! [`FeatureFlagsStore::resolve_family_experiment_arms`] and
//! [`FeatureFlagsStore::family_experiment_arm`], which take the arm the family
//! already holds; these cannot see one, so a decision made with them could move
//! a family between arms.
use super::*;

/// Every running family-level experiment's first assignment, on a driver and a
/// root every experiment applies to.
pub(crate) fn resolve_arms(
    specs: &[ExperimentSpec],
    flag: &dyn Fn(&str) -> bool,
    bucket_for_key: &dyn Fn(&str) -> u8,
) -> ExperimentArmSet {
    specs
        .iter()
        .filter(|spec| spec.lane != Some(ExperimentLane::CoordinatorContext))
        .filter_map(|spec| {
            let state = experiment_state(specs, spec.key, flag);
            first_assignment(spec, state, bucket_for_key(spec.key)).map(|arm| (spec.key, arm))
        })
        .collect()
}

/// The first assignment of a standard-reasoning family on `driver`
/// (`None`: every experiment applies).
pub(crate) fn resolve_arms_for_driver(
    specs: &[ExperimentSpec],
    driver: Option<&str>,
    flag: &dyn Fn(&str) -> bool,
    bucket_for_key: &dyn Fn(&str) -> u8,
) -> ExperimentArmSet {
    resolve_arms_for_launch(specs, driver, Some("standard"), flag, bucket_for_key)
}

/// The first assignment of a family on `driver` whose root has
/// `root_reasoning`.
pub(crate) fn resolve_arms_for_launch(
    specs: &[ExperimentSpec],
    driver: Option<&str>,
    root_reasoning: Option<&str>,
    flag: &dyn Fn(&str) -> bool,
    bucket_for_key: &dyn Fn(&str) -> u8,
) -> ExperimentArmSet {
    let Some(first_driver) = driver else {
        return resolve_arms(specs, flag, bucket_for_key);
    };
    resolve_family_arms(
        specs,
        flag,
        &FamilyAtLaunch {
            first_driver,
            root_reasoning,
            recorded: &|_| None,
            eligible: &|_| true,
            bucket_for_key,
        },
    )
}

impl FeatureFlagsStore {
    pub(crate) fn is_experiment_treated(&self, key: &str, bucket: u8) -> bool {
        self.family_experiment_arm(key, None, bucket)
            .is_some_and(ExperimentArm::is_treated)
    }

    pub(crate) fn resolve_experiment_arms(&self, bucket_for_key: impl Fn(&str) -> u8) -> ExperimentArmSet {
        resolve_arms(self.experiment_specs(), &|name| self.is_enabled(name), &bucket_for_key)
    }

    pub(crate) fn resolve_experiment_arms_for_driver(
        &self,
        driver: &str,
        bucket_for_key: impl Fn(&str) -> u8,
    ) -> ExperimentArmSet {
        self.resolve_experiment_arms_for_launch(driver, Some("standard"), bucket_for_key)
    }

    pub(crate) fn resolve_experiment_arms_for_launch(
        &self,
        driver: &str,
        root_reasoning: Option<&str>,
        bucket_for_key: impl Fn(&str) -> u8,
    ) -> ExperimentArmSet {
        self.resolve_family_experiment_arms(driver, root_reasoning, |_| None, |_| true, bucket_for_key)
    }
}
