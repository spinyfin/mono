use crate::flags::TERSE_WORKER_OUTPUT_EXPERIMENT;
use crate::flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 30;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: TERSE_WORKER_OUTPUT_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-02",
    outcome: RetiredExperimentOutcome::Restarted,
    successor: Some(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
};
