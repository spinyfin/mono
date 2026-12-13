use crate::flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 65;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-05",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};
