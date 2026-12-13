use crate::flags::DELTA_REREVIEW_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 70;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: DELTA_REREVIEW_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-06",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
