//! Sample health and explicitly approximate experiment forecasts.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentHealth {
    pub overall: ExperimentCohortHealth,
    pub by_driver: Vec<ExperimentCohortHealth>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentCohortHealth {
    pub driver: Option<String>,
    pub sample_ratio: ExperimentSampleRatio,
    pub arms: Vec<ExperimentArmHealth>,
    /// Exclusions attributed to the unique recorded arm, or `unassigned`.
    pub excluded: Vec<ExperimentExcludedFamilies>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentSampleRatio {
    pub treatment_families: u64,
    pub control_families: u64,
    pub expected_treatment_share: f64,
    pub two_sided_p_value: Option<f64>,
    pub warning: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentExcludedFamilies {
    pub arm: String,
    pub reason: String,
    pub families: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentArmHealth {
    pub arm: String,
    /// Known matching runs; absent when no stage is defined. With unknown
    /// predicate records this is a lower bound, never an imputed zero.
    pub qualifying_events: Option<u64>,
    pub unknown_qualification_runs: u64,
    pub qualifying_events_per_day: Option<f64>,
    pub window_days: Option<f64>,
    pub comparison_projection: ExperimentGateProjection,
    pub guardrail_projection: Option<ExperimentGateProjection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentGateProjection {
    pub required_per_arm: u64,
    pub unit: String,
    pub observed: u64,
    pub days_remaining: Option<f64>,
    pub projected_epoch_s: Option<i64>,
    pub not_projected_reason: Option<String>,
}
