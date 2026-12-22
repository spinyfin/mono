use crate::flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 180;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    }),
    key: CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::Only(&["claude"]),
    on: "2026-12-22",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_lean_environment_has_no_controls_but_keeps_historical_arms() {
        let dir = tempfile::tempdir().unwrap();
        let flags = crate::FeatureFlagsStore::new(dir.path().join("flags.toml"));
        assert_eq!(flags.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT), None);
        assert_eq!(flags.get("claude_lean_environment_v2_ab_split"), None);
        assert!(flags.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).is_err());
        assert!(flags.set("claude_lean_environment_v2_ab_split", true).is_err());
        assert_eq!(
            crate::retired_experiment(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(&RETIRED)
        );
        let arms = crate::ExperimentArmSet::decode(r#"{"claude_lean_environment_v2":"treatment"}"#).unwrap();
        assert_eq!(arms.encode(), r#"{"claude_lean_environment_v2":"treatment"}"#);
    }
}
