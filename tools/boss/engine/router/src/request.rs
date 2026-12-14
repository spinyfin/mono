use std::collections::BTreeMap;

use boss_protocol::{EffortLevel, ReasoningMode, ReviewProfile};
use serde::{Deserialize, Serialize};

use crate::{DeclaredOverlay, WorkContext};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct Signals {
    pub effort_level: Option<EffortLevel>,
    pub reasoning: Option<ReasoningMode>,
    pub product: Option<String>,
    pub family: Option<String>,
    #[builder(default)]
    pub family_ci_fix_loops: u32,
    #[builder(default)]
    pub family_revisions: u32,
    pub family_first_driver: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionMode {
    Shadow,
    Enforced,
}

/// Pins are already resolved from row overrides and product defaults by the
/// caller. Multiple constraints intersect; an impossible pin waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub source: PinSource,
    #[serde(flatten)]
    pub target: PinTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinSource {
    Owner,
    ProductDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinTarget {
    Driver(String),
    Model(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteRequest {
    pub work_item_id: String,
    /// Caller-supplied timestamp; routing never reads a clock.
    pub decided_at: String,
    pub mode: DecisionMode,
    pub work: WorkContext,
    #[builder(default)]
    pub signals: Signals,
    #[builder(default)]
    pub pins: Vec<Pin>,
    #[builder(default)]
    pub overlays: Vec<DeclaredOverlay>,
    /// Immutable batch classification, independent of the author's driver.
    pub review_profile: Option<ReviewProfile>,
    /// Persisted batch effort, independent of the owning task's effort.
    pub review_effort: Option<EffortLevel>,
    pub product_default_model: Option<String>,
    #[builder(default)]
    pub design_reasoning_effort_xhigh: bool,
    pub legacy_driver: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetSnapshot {
    /// Missing entries are unavailable, never implicitly enabled.
    pub drivers: BTreeMap<String, DriverState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverState {
    pub enabled: bool,
    /// Active holds, including inherited allowance and host restrictions.
    /// The adapter owns expiry and supplies only currently active holds.
    pub holds: Vec<Hold>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub reason: String,
    /// Earliest possible release, Unix seconds. None requires a state change.
    pub next_eligible_at: Option<i64>,
}
