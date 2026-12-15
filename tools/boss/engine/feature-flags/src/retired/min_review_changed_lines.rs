use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 130;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "pre_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    }),
    key: "min_review_changed_lines",
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-15",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};
