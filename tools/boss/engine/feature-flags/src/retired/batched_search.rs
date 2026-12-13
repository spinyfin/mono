use crate::experiments::BATCHED_SEARCH_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 10;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: BATCHED_SEARCH_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-01",
    outcome: RetiredExperimentOutcome::Dropped,
    successor: None,
};
