use crate::flags::SUPERVISOR_STANDARD_TIER_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 90;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: SUPERVISOR_STANDARD_TIER_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-08",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
