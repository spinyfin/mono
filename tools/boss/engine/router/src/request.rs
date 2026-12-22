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

impl RouteRequest {
    pub(crate) fn pins_driver(&self, driver: &str) -> bool {
        self.pins
            .iter()
            .any(|pin| matches!(&pin.target, PinTarget::Driver(pinned) if pinned == driver))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceId {
    Claude,
    Codex,
    Grok,
    Gemini,
    ThirdParty,
    KiroPlan,
    /// Pay-per-token allowance with no quota window, bounded by its adaptive
    /// concurrency cap (projected by `engine/router-fleet`) and throttle
    /// signals (429 escalation delivered as driver holds).
    BedrockPayPerToken,
}

impl AllowanceId {
    pub const ALL: &[Self] = &[
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::Gemini,
        Self::ThirdParty,
        Self::KiroPlan,
        Self::BedrockPayPerToken,
    ];

    pub fn bindings(driver: &str) -> &'static [Self] {
        match driver {
            "claude" => &[Self::Claude],
            "codex" => &[Self::Codex],
            "grok" => &[Self::Grok],
            "agy" => &[Self::Gemini],
            "agy-3p" => &[Self::ThirdParty, Self::Gemini],
            "kiro" => &[Self::KiroPlan],
            "bedrock" => &[Self::BedrockPayPerToken],
            _ => &[],
        }
    }

    pub fn consumers(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["claude"],
            Self::Codex => &["codex"],
            Self::Grok => &["grok"],
            Self::Gemini => &["agy", "agy-3p"],
            Self::ThirdParty => &["agy-3p"],
            Self::KiroPlan => &["kiro"],
            Self::BedrockPayPerToken => &["bedrock"],
        }
    }

    /// True for pay-per-token allowances with no quota window. Admission is
    /// bounded by per-driver concurrency caps and throttle holds rather than
    /// quota windows or the bounded unknown-reading ledger.
    pub fn is_pay_per_token(self) -> bool {
        matches!(self, Self::BedrockPayPerToken)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowRole {
    /// Contributes to sustainable workers and bands. Never manufactures a hold.
    Pacing,
    /// Exhaustion is a provider hold supplied separately; this reading still
    /// moves bands and can exhaust the included budget.
    DispatchLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleStatus {
    Fresh,
    Stale,
    Pending,
    Unavailable,
    /// Unused bucket or epoch-zero reset. Unknown, never unlimited capacity.
    ResetSentinel,
}

/// Included plan state, independent of whether funded credits cover dispatch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncludedBudget {
    #[default]
    Unknown,
    Available,
    UsedUp,
    /// Claude does not report a separate included-budget balance.
    InferredUsedUp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct QuotaWindow {
    #[serde(default)]
    #[builder(default)]
    pub included_budget: IncludedBudget,
    /// Effective fresh, enabled funded coverage, separate from raw plan readings.
    #[serde(default)]
    #[builder(default)]
    pub funded_credit_coverage: bool,
    /// Per-consumer overlap since this window's observation, including consumers
    /// without their own successful probe. None supports older snapshot callers.
    #[serde(default)]
    pub worker_seconds_by_consumer: Option<BTreeMap<String, u64>>,
    pub id: String,
    pub allowance: AllowanceId,
    #[builder(default = WindowRole::Pacing)]
    pub role: WindowRole,
    #[serde(default)]
    #[builder(default)]
    pub used_bps: u32,
    pub credits_used_milli: Option<u64>,
    pub credits_total_milli: Option<u64>,
    /// Unmeasured extra/trial/add-on credits. Ignored until `extra_credits_measured`.
    #[serde(default)]
    #[builder(default)]
    pub extra_credits_milli: u64,
    #[serde(default)]
    #[builder(default)]
    pub extra_credits_measured: bool,
    pub extra_credits_expiry_epoch_s: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub observed_at_epoch_s: i64,
    pub resets_at_epoch_s: Option<i64>,
    /// Date-only reset (`YYYY-MM-DD`). Horizon is the conservative UTC−12 bound.
    pub resets_at_date: Option<String>,
    #[serde(default)]
    #[builder(default)]
    pub reset_is_bound: bool,
    #[builder(default = SampleStatus::Fresh)]
    pub status: SampleStatus,
    /// Measured percentage burn. `None` uses the policy prior when the window has a duration.
    pub burn_bps_per_worker_hour: Option<u32>,
    /// Measured credit burn. `None` with a zero policy prior is unknown for Kiro.
    pub credit_burn_milli_per_worker_hour: Option<u32>,
    /// 0 means unsized (Kiro monthly). Percentage priors are not applied.
    #[serde(default)]
    #[builder(default)]
    pub window_minutes: u32,
    /// Optional ceiling from the last usable reading so stale projections never
    /// increase sustainable capacity above the last computed figure.
    #[serde(default)]
    pub last_sustainable_milli: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BurnInterval {
    pub allowance: AllowanceId,
    pub window_id: String,
    pub start_epoch_s: i64,
    pub end_epoch_s: i64,
    pub start_used_bps: u32,
    pub end_used_bps: u32,
    pub start_credits_milli: Option<u64>,
    pub end_credits_milli: Option<u64>,
    pub native_worker_seconds: u64,
    #[serde(default)]
    #[builder(default)]
    pub auxiliary_worker_seconds: u64,
    #[serde(default)]
    #[builder(default)]
    pub crossed_reset: bool,
    #[serde(default)]
    #[builder(default)]
    pub crossed_billing_period: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedAdmissionLedger {
    pub entries: BTreeMap<AllowanceId, AdmissionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionEntry {
    pub remaining: u8,
    pub in_flight: u8,
    #[serde(default)]
    pub baselines: BTreeMap<String, SampleFingerprint>,
    /// Decision time of the consume that emptied this slot. Observation lag is
    /// measured from this instant, not from the baseline sample timestamp.
    #[serde(default)]
    pub consumed_at_epoch_s: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleFingerprint {
    pub observed_at_epoch_s: i64,
    pub used_bps: u32,
    pub credits_used_milli: Option<u64>,
    #[serde(default)]
    pub resets_at_epoch_s: Option<i64>,
    #[serde(default)]
    pub resets_at_date: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetSnapshot {
    /// Missing entries are unavailable, never implicitly enabled.
    pub drivers: BTreeMap<String, DriverState>,
    /// Caller-supplied; routing never reads a clock.
    #[serde(default)]
    pub now_epoch_s: i64,
    #[serde(default)]
    pub admission: BoundedAdmissionLedger,
    #[serde(default)]
    pub burn_intervals: Vec<BurnInterval>,
}

/// Active per-driver concurrency cap projected from `work-db` (for example
/// Bedrock's default 1-worker hard cap or Kiro's adaptive credit-rate cap).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencyCap {
    /// Effective maximum concurrent executions for this driver.
    pub limit: u32,
    /// Live executions (`claimed` / `running` / `waiting_human`) against `limit`.
    pub occupancy: u32,
    /// Earliest recheck instant, Unix seconds. `None` requires a state change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_eligible_at: Option<i64>,
    /// Optional human-readable hold reason when `occupancy >= limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ConcurrencyCap {
    /// True when the driver has no free concurrency headroom.
    pub fn at_limit(&self) -> bool {
        self.occupancy >= self.limit
    }
}

/// Fresh credit-coverage state projected from `work-db` for drivers whose
/// plan windows can be covered by funded usage credits (`claude_credit_aware`,
/// `codex_credit_aware`) or Antigravity AI credits (`agy_credit_aware`).
/// Mirrors `work-db`'s `available()` projection: true only when the driver's
/// credit-aware switch is on, the observation is fresh, and credits are usable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverCreditCoverage {
    /// Whether the driver's credit-aware switch is enabled.
    pub enabled: bool,
    /// Whether the latest credit observation is fresh and usable according to
    /// the driver's provider-specific availability check.
    pub available: bool,
}

impl DriverCreditCoverage {
    /// True when funded credits actively cover exhausted plan windows.
    pub fn covers_plan_window(&self) -> bool {
        self.enabled && self.available
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverState {
    #[builder(default)]
    pub enabled: bool,
    /// Active holds, including inherited allowance and host restrictions.
    /// The adapter owns expiry and supplies only currently active holds.
    #[serde(default)]
    #[builder(default)]
    pub holds: Vec<Hold>,
    /// Active per-driver concurrency cap, when the driver is capped.
    /// `None` means unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyCap>,
    /// Credit-coverage state projected from `work-db` (`claude_credit_aware`,
    /// `codex_credit_aware`, `agy_credit_aware`). When present and covering,
    /// exhausted plan windows do not produce a `Held` / `BudgetStop` refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_coverage: Option<DriverCreditCoverage>,
    #[serde(default)]
    #[builder(default)]
    pub windows: Vec<QuotaWindow>,
    #[serde(default)]
    #[builder(default)]
    pub running: u32,
    /// Cumulative worker-seconds on this driver since the current-period reading.
    #[serde(default)]
    #[builder(default)]
    pub worker_seconds_since_reading: u64,
    #[serde(default)]
    #[builder(default)]
    pub queued_finish: u32,
    #[serde(default)]
    #[builder(default)]
    pub queued_start: u32,
    #[serde(default)]
    #[builder(default)]
    pub queued_background: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub reason: String,
    /// Earliest possible release, Unix seconds. None requires a state change.
    pub next_eligible_at: Option<i64>,
}
