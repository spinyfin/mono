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

/// Owner pins are the caller's resolved row overrides (`--driver`, `--model`).
/// Product default models belong in [`RouteRequest::product_default_model`], or
/// equivalently as `Pin { source: ProductDefault, target: Model }` — both yield
/// to reasoning, dedicated tier, and driver vocabulary. Owner model pins remain
/// hard overrides. Multiple constraints intersect; an impossible pin waits.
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
    /// Product default model. Yields to reasoning, dedicated tier, and driver
    /// vocabulary. Adapters should set this field (or a `ProductDefault` model
    /// pin, which `resolve` folds into the same slot) rather than an owner pin.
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
