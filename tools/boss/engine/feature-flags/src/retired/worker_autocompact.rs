use crate::experiments::WORKER_AUTOCOMPACT_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 20;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: WORKER_AUTOCOMPACT_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::Only(&["claude"]),
    on: "2026-12-01",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
