use crate::flags::CI_AS_BUILD_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 110;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: CI_AS_BUILD_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-09",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
