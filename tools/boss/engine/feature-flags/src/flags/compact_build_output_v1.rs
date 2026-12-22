use crate::{
    ApplicableDrivers, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
    QualificationSource,
};

pub const COMPACT_BUILD_OUTPUT_EXPERIMENT: &str = "compact_build_output_v1";
pub const RANK: u32 = 325;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COMPACT_BUILD_OUTPUT_EXPERIMENT,
    description: "Explicit compact Bazel output for local Claude and Codex implementation workers, with private full logs on demand. Ships inert; disabling restores subsequent launches.",
    category: "experiments",
    default_enabled: false,
    capability_id: None,
};
pub const EXPERIMENT_PRIORITY: u32 = 190;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment receives an explicit compact build/test command; control uses original output. Actual command use is recorded separately from assignment.",
    key: COMPACT_BUILD_OUTPUT_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude", "codex"]),
        run_predicate: None,
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
    },
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    326,
    FeatureFlagSpec {
        name: "compact_build_output_v1_ab_split",
        description: "Stable half-family split for compact_build_output_v1. Off treats all eligible families while the experiment is enabled.",
        category: "experiments",
        default_enabled: true,
        capability_id: None,
    },
)];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExperimentArm, ExperimentState, FeatureFlagsStore};

    #[test]
    fn compact_build_inert_split_lane_and_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let flags = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
        flags.load().unwrap();
        assert_eq!(
            flags.experiment_state(COMPACT_BUILD_OUTPUT_EXPERIMENT),
            ExperimentState::Off
        );
        assert!(flags.is_enabled("compact_build_output_v1_ab_split"));
        flags.set(COMPACT_BUILD_OUTPUT_EXPERIMENT, true).unwrap();
        assert_eq!(
            flags
                .resolve_experiment_arms(|_| 0)
                .get(COMPACT_BUILD_OUTPUT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            flags
                .resolve_experiment_arms(|_| 99)
                .get(COMPACT_BUILD_OUTPUT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );
        flags.set("containing_project_slim_v2", true).unwrap();
        assert_eq!(
            flags.experiment_state(COMPACT_BUILD_OUTPUT_EXPERIMENT),
            ExperimentState::Held {
                holder: "containing_project_slim_v2"
            }
        );
        flags.set("containing_project_slim_v2", false).unwrap();
        flags.set("compact_build_output_v1_ab_split", false).unwrap();
        assert!(
            flags
                .resolve_experiment_arms(|_| 99)
                .is_treated(COMPACT_BUILD_OUTPUT_EXPERIMENT)
        );
        flags.set("token_experiments", false).unwrap();
        assert_eq!(
            flags.experiment_state(COMPACT_BUILD_OUTPUT_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(
            EXPERIMENT.focus.primary_metric(),
            crate::ExperimentPrimaryMetric::TokensPerFinishedFamily
        );
    }
}
