use crate::flags::POST_MERGE_REVIEW_SONNET_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 130;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "post_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    }),
    key: POST_MERGE_REVIEW_SONNET_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-15",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
