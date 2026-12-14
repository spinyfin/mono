//! Sample health and explicitly approximate experiment forecasts.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentHealth {
    /// Standing checks on enrolled families, before PR/stage outcome exclusions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<ExperimentBalance>,
    pub overall: ExperimentCohortHealth,
    pub by_driver: Vec<ExperimentCohortHealth>,
}

/// Separate sample-ratio checks within each observed population group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentBalance {
    pub by_first_driver: Vec<ExperimentBalanceGroup>,
    pub by_product: Vec<ExperimentBalanceGroup>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentBalanceGroup {
    /// Stable product id or driver slug; absent for unknown metadata.
    pub key: Option<String>,
    pub label: String,
    pub sample_ratio: ExperimentSampleRatio,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentCohortHealth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<super::ExperimentVerdict>,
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

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentArmHealth {
    pub arm: String,
    /// Known matching runs; absent when no stage is defined or when every run
    /// in the window has unknown qualification (never an imputed zero). With
    /// partial unknown predicate records this is a lower bound over measured runs.
    pub qualifying_events: Option<u64>,
    pub unknown_qualification_runs: u64,
    /// Subset of `unknown_qualification_runs` whose `created_at` predates
    /// `qualification_recorded_since`.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[builder(default)]
    pub unknown_qualification_runs_before_recording: u64,
    /// Subset of `unknown_qualification_runs` whose `created_at` is at or after
    /// `qualification_recorded_since` (for example spoke launches or older
    /// engine binaries that launched without a qualification record).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[builder(default)]
    pub unknown_qualification_runs_after_recording: u64,
    /// UTC timestamp when launch-time qualification recording began for this
    /// experiment's qualification source, populated when `unknown_qualification_runs > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification_recorded_since: Option<String>,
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
    /// True when the gate unit is qualifying events and every candidate run in
    /// the window has unknown qualification, so `observed` is unknown rather than zero.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub observed_unknown: bool,
    pub days_remaining: Option<f64>,
    pub projected_epoch_s: Option<i64>,
    pub not_projected_reason: Option<String>,
}
