use crate::flags::REVISION_GATE_BAR_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

// Preserve the historical retirement order.
pub const ORDER: u32 = 120;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "review_finding_revision",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    }),
    key: REVISION_GATE_BAR_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-10",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
