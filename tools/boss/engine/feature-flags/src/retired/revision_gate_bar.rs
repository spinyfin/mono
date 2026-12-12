use crate::flags::REVISION_GATE_BAR_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 120;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    key: REVISION_GATE_BAR_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-10",
    outcome: RetiredExperimentOutcome::Adopted,
    successor: None,
};
