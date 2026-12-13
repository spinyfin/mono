use crate::experiments::RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
use crate::flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
use crate::{ApplicableDrivers, RetiredExperiment, RetiredExperimentOutcome};

// Preserve the historical retirement order.
pub const ORDER: u32 = 40;

pub const RETIRED: RetiredExperiment = RetiredExperiment {
    reporting_focus: None,
    key: RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
    applicable_drivers: ApplicableDrivers::Only(&["claude"]),
    on: "2026-12-03",
    outcome: RetiredExperimentOutcome::Restarted,
    successor: Some(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
};
