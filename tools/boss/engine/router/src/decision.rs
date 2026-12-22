use serde::{Deserialize, Serialize};

use crate::{Band, BoundedAdmissionLedger, DecisionMode, OverlayRecord, Pin, Signals, WorkClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Legacy,
    Standard,
    Strong,
    DesignInvestigation,
    ReviewFast,
    ReviewBalanced,
    ReviewStrong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Admissible,
    Chosen,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    SwitchedOff,
    Unavailable,
    UnknownDriver,
    MissingCapability,
    PendingRoleQualification,
    PendingTierQualification,
    ModelResolution,
    OwnerPin,
    Held,
    MissingFit,
    MissingReviewProfile,
    BudgetStop,
    Paced,
    Reserved,
    Metered,
    AdmissionConsumed,
    StaleCap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityBand {
    Open,
    Paced,
    Reserved,
    Metered,
    Held,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct Candidate {
    pub driver: String,
    pub model: Option<String>,
    /// The effective provider setting, including None for Kiro Ergo.
    pub effort: Option<String>,
    pub model_source: Option<String>,
    pub effort_source: Option<String>,
    pub group: Option<usize>,
    pub band: CapacityBand,
    pub weight: u32,
    #[serde(default)]
    #[builder(default)]
    pub spendable_bps: u32,
    #[serde(default)]
    #[builder(default)]
    pub capacity_unknown: bool,
    #[serde(default)]
    #[builder(default)]
    pub bounded_admission: bool,
    pub verdict: Verdict,
    pub rejection: Option<Rejection>,
    pub reason: Option<String>,
    pub next_eligible_at: Option<i64>,
}

impl Candidate {
    pub(crate) fn reject(&mut self, rejection: Rejection, reason: impl Into<String>) {
        self.verdict = Verdict::Rejected;
        self.weight = 0;
        self.rejection = Some(rejection);
        self.reason = Some(reason.into());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    Pin,
    OnlyCandidate,
    Weighted,
    NextGroup,
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub driver: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    /// Exact 53-bit integer from a domain-separated SHA-256 hash (`0 .. 2^53`).
    pub point: u64,
    pub group: usize,
}

impl Pick {
    /// Unit-interval point in `[0.0, 1.0)` derived from [`Self::point`].
    pub fn unit_point(&self) -> f64 {
        self.point as f64 / (1_u64 << 53) as f64
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RouteOutcome {
    Route {
        route: Choice,
    },
    Wait {
        reason: String,
        next_eligible_at: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteDecision {
    pub decided_at: String,
    pub mode: DecisionMode,
    pub policy: String,
    pub work_class: WorkClass,
    pub band: Band,
    pub tier: Tier,
    pub signals: Signals,
    pub pins: Vec<Pin>,
    pub overlays: Vec<OverlayRecord>,
    pub candidates: Vec<Candidate>,
    pub pick: Option<Pick>,
    pub basis: Basis,
    pub legacy_driver: Option<String>,
    /// Ledger after observing this fleet and consuming a bounded admission
    /// if this decision chose one. Persistence belongs to the engine adapter.
    #[serde(default)]
    pub admission: BoundedAdmissionLedger,
    #[serde(flatten)]
    pub outcome: RouteOutcome,
}
