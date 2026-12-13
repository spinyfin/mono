use crate::flags::POST_MERGE_REVIEW_SLIM_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 60;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: POST_MERGE_REVIEW_SLIM_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-03",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
