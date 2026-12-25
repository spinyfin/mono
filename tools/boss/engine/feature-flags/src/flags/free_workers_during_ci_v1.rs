use crate::{
    ApplicableDrivers, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
    QualificationSource,
};

pub const FREE_WORKERS_DURING_CI_EXPERIMENT: &str = "free_workers_during_ci_v1";
pub const RANK: u32 = 497;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FREE_WORKERS_DURING_CI_EXPERIMENT,
    description: "End eligible workers after confirmed-head delivery while the engine watches CI. Control waits for CI. Ships inert; switching off restores subsequent launches without dropping accepted CI holds.",
    category: "experiments",
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    498,
    FeatureFlagSpec {
        name: "free_workers_during_ci_v1_ab_split",
        description: "Stable 50/50 PR-family assignment for free_workers_during_ci_v1. Off treats all eligible families while the experiment is on.",
        category: "experiments",
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT_PRIORITY: u32 = 200;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: FREE_WORKERS_DURING_CI_EXPERIMENT,
    description: "Release workers during CI; compare whole-family estimated cost, recorded slot time, merge time and CI quality.",
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
    },
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExperimentArm, ExperimentState, tests::store};

    #[test]
    fn inert_half_split_lane_and_stop() {
        let (_tmp, flags) = store();
        let key = FREE_WORKERS_DURING_CI_EXPERIMENT;
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        flags.set(key, true).unwrap();
        assert_eq!(
            flags.resolve_experiment_arms(|_| 49).get(key),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            flags.resolve_experiment_arms(|_| 50).get(key),
            Some(ExperimentArm::Control)
        );
        flags.set("ci_as_checkleft", true).unwrap();
        assert!(matches!(flags.experiment_state(key), ExperimentState::Held { .. }));
        flags.set("ci_as_checkleft", false).unwrap();
        flags.set("free_workers_during_ci_v1_ab_split", false).unwrap();
        assert!(flags.is_experiment_treated(key, 99));
        flags.set(key, false).unwrap();
        assert!(!flags.is_experiment_treated(key, 0));
        flags.set(key, true).unwrap();
        flags.set("token_experiments", false).unwrap();
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
    }
}
