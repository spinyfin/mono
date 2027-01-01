//! Read-only routing reports. Times are Unix epoch seconds.

use serde::{Deserialize, Serialize};

/// One stored routing decision row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteDecision {
    pub id: i64,
    pub execution_id: String,
    pub decided_at: i64,
    pub mode: String,
    pub policy_digest: String,
    pub work_class: String,
    pub band: String,
    pub tier: String,
    pub chosen_driver: Option<String>,
    pub chosen_model: Option<String>,
    pub chosen_effort: Option<String>,
    pub basis: String,
    pub legacy_driver: Option<String>,
    pub wait_reason: Option<String>,
    pub next_eligible_at: Option<i64>,
    pub launch_outcome: Option<String>,
    pub trial_key: Option<String>,
    pub trial_arm: Option<String>,
    /// JSON payload holding the input snapshot and candidate list, or `None`
    /// after the 30-day snapshot clearing pass has run on this row.
    pub snapshot_json: Option<String>,
}

/// Optional filters for listing route decisions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(default)]
pub struct RouteDecisionFilter {
    /// Filter by `chosen_driver`.
    pub driver: Option<String>,
    /// Filter by `work_class`.
    pub work_class: Option<String>,
    /// Filter by `band`.
    pub band: Option<String>,
    /// Filter by `basis`.
    pub basis: Option<String>,
    /// Filter by `mode`.
    pub mode: Option<String>,
    /// Filter by `trial_key`.
    pub trial_key: Option<String>,
    /// Filter by `launch_outcome`.
    pub launch_outcome: Option<String>,
    /// Inclusive lower bound on `decided_at` (Unix epoch seconds).
    pub since_epoch_s: Option<i64>,
    /// Inclusive upper bound on `decided_at` (Unix epoch seconds).
    pub until_epoch_s: Option<i64>,
    /// Maximum number of rows to return (`None` uses
    /// 200; capped at
    /// 10,000).
    pub limit: Option<u32>,
}

#[cfg(test)]
mod tests;
