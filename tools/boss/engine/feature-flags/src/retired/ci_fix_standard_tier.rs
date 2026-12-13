use crate::flags::CI_FIX_STANDARD_TIER_EXPERIMENT;
use crate::flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 100;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: CI_FIX_STANDARD_TIER_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::All,
    on: "2026-12-08",
    outcome: RetiredExperimentOutcome::Restarted,
    successor: Some(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
};
