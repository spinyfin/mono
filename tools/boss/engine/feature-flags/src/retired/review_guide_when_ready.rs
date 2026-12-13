use crate::flags::REVIEW_GUIDE_WHEN_READY_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 50;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: REVIEW_GUIDE_WHEN_READY_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-03",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
