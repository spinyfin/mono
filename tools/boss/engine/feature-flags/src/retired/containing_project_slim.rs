use crate::flags::CONTAINING_PROJECT_SLIM_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 140;
pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        primary_stage: "review_guide",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
    }),
    key: "containing_project_slim",
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-15",
    outcome: RetiredExperimentOutcome::Restarted,
    successor: Some(CONTAINING_PROJECT_SLIM_EXPERIMENT),
};
