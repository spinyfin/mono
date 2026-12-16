use crate::flags::POST_MERGE_FOLLOWUP_BAR_EXPERIMENT;
use crate::{
    ApplicableDrivers, ExperimentFocus, GuardrailSample, QualificationSource, RetiredExperiment,
    RetiredExperimentOutcome,
};

pub const ORDER: u32 = 160;
pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: Some(ExperimentFocus {
        primary_stage: "post_merge_follow_up",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
    }),
    key: "post_merge_followup_bar",
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-16",
    outcome: RetiredExperimentOutcome::Restarted,
    successor: Some(POST_MERGE_FOLLOWUP_BAR_EXPERIMENT),
};
