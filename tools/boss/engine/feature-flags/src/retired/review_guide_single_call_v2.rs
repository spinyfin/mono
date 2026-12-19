use crate::flags::REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 170;
pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        primary_stage: "review_guide",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
    }),
    key: "review_guide_single_call_v2",
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-17",
    outcome: RetiredExperimentOutcome::Restarted,
    successor: Some(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT),
};
