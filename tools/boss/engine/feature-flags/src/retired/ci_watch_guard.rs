use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 130;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    }),
    key: "ci_watch_guard",
    applicable_drivers: ApplicableDrivers::Only(&["claude"]),
    on: "2026-12-15",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_guard_has_no_controls_but_keeps_historical_arms() {
        let dir = tempfile::tempdir().unwrap();
        let flags = crate::FeatureFlagsStore::new(dir.path().join("flags.toml"));
        assert_eq!(flags.get("ci_watch_guard"), None);
        assert_eq!(flags.get("ci_watch_guard_ab_split"), None);
        assert!(flags.set("ci_watch_guard", true).is_err());
        assert!(flags.set("ci_watch_guard_ab_split", true).is_err());
        assert_eq!(crate::retired_experiment("ci_watch_guard"), Some(&RETIRED));
        let arms = crate::ExperimentArmSet::decode(r#"{"ci_watch_guard":"treatment"}"#).unwrap();
        assert_eq!(arms.encode(), r#"{"ci_watch_guard":"treatment"}"#);
    }
}
