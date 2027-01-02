//! Router capacity as observed by the engine, without provider probes.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterStateReport {
    pub generated_at_epoch_s: i64,
    pub policy_digest: String,
    pub drivers: Vec<RouteDriverState>,
    /// Classes whose policy fit has exactly one distinct driver, regardless of
    /// temporary health, capacity, or switch state.
    pub single_driver_classes: Vec<RouteSingleDriverClass>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteDriverState {
    pub driver: String,
    pub enabled: bool,
    /// `healthy` or `held`; active holds are included separately.
    pub health: String,
    pub holds: Vec<RouteHold>,
    pub concurrency: Option<RouteConcurrencyCap>,
    /// Funded usage-credit coverage for drivers whose plan windows can be
    /// covered past exhaustion. `None` when the driver has no credit-aware
    /// projection or no observation has been recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_coverage: Option<RouteCreditCoverage>,
    pub running_workers: u32,
    /// Effective capacity band for ordinary start work, not a launch verdict.
    pub band: String,
    /// Thousandths of a worker; unknown if any required allowance is unknown.
    pub sustainable_workers_milli: Option<u32>,
    pub allowances: Vec<RouteAllowanceState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteHold {
    pub reason: String,
    pub next_eligible_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteConcurrencyCap {
    pub limit: u32,
    pub occupancy: u32,
    pub next_eligible_at: Option<i64>,
    pub reason: Option<String>,
}

/// Effective credit coverage for drivers whose plan windows can be covered by
/// funded usage credits, copied from the router's `DriverCreditCoverage`.
/// `work-db` stores one answer (credit-aware switch on, observation fresh and
/// credits usable), so the engine sends that same value in both fields.
/// Neither field alone reports the switch: `false` can mean the switch is off
/// or the credits are exhausted, stale or missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCreditCoverage {
    pub enabled: bool,
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteAllowanceState {
    pub allowance: String,
    pub consumers: Vec<String>,
    pub running_workers: u32,
    pub band: String,
    pub sustainable_workers_milli: Option<u32>,
    pub windows: Vec<RouteWindowState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteWindowState {
    pub id: String,
    /// Provider-reported duration; absent for unsized windows and older engines.
    #[serde(default)]
    pub window_minutes: Option<u32>,
    pub role: String,
    pub status: String,
    pub included_budget: String,
    pub observed_at_epoch_s: i64,
    pub used_bps: u32,
    pub credits_used_milli: Option<u64>,
    pub credits_total_milli: Option<u64>,
    pub resets_at_epoch_s: Option<i64>,
    pub resets_at_date: Option<String>,
    pub reset_is_bound: bool,
    /// Effective burn used by the policy, including its cold-start prior.
    pub burn_bps_per_worker_hour: Option<u32>,
    pub credit_burn_milli_per_worker_hour: Option<u32>,
    /// `measured`, `prior`, or `unknown`.
    pub burn_source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteSingleDriverClass {
    pub work_class: String,
    pub driver: String,
}
