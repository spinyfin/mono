//! Read-only token-cost reporting types — backs the `boss cost` CLI
//! surface (`boss cost task`, `boss cost window`, `boss cost top`).
//!
//! These aggregate `work_runs`' recorded per-run token columns
//! (`input_tokens`, `output_tokens`, `cache_creation_tokens`,
//! `cache_read_tokens`, `agent_active_ms`). Token counts are the
//! measured, exact figures the system recorded; any USD figure
//! derived from them is an *estimate* against a human-maintained
//! pricing table (the `boss-cost-pricing` crate) and is
//! always optional and clearly separated from the token totals.
//!
//! ## NULL vs. zero
//!
//! Per-run token capture did not exist before 2026-07-27T09:23:00Z
//! (2026-07-27 04:23 America/Chicago). Runs before that instant have
//! NULL token columns — the cost is unknown, not zero. A run that
//! failed before ever reaching a model legitimately has zero tokens
//! recorded. [`CostMeasurement`] keeps these distinct:
//! `runs_unmeasured` counts rows with no recorded token category
//! (excluded from every token sum); `runs_zero` counts rows with a
//! real, recorded zero. Token sums are never computed by coalescing
//! NULL to zero.

use serde::{Deserialize, Serialize};

/// Canonical driver slug for Kiro (`kiro-cli`). Kept alongside the cost wire
/// types until production model registration lands so capture, reporting and
/// exclusions share one constant without registering production allocation.
pub const DRIVER_SLUG_KIRO: &str = "kiro";

/// Canonical credit unit string for Kiro runs.
pub const PROVIDER_CREDIT_UNIT_KIRO: &str = "kiro_credit";

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_unknown_input_convention(value: &crate::InputConvention) -> bool {
    *value == crate::InputConvention::Unknown
}

/// Per-run provider credits stored in a non-token unit (for example Kiro
/// credits). Main, auxiliary and delegated portions stay separate; an
/// unrecorded portion is `None` (unknown, never zero).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RunProviderCredits {
    /// Canonical unit identifier (e.g. `"kiro_credit"`).
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated: Option<f64>,
    /// How the headline `main` amount was assembled (`"session_cumulative"`,
    /// `"turn_sum"`, or `"mixed"`), when `main` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
}

/// Credit-only aggregate in one provider unit across a set of runs.
///
/// Main, auxiliary and delegated portions are summed independently and never
/// combined with each other, with tokens, or with dollars. A portion with no
/// recorded value on any run stays `None` (unknown, never zero). When only a
/// subset of credited runs reported a portion, its sum is kept alongside the
/// exact run count (`runs_with_*`) so callers present it as a floor rather than
/// a complete sum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ProviderCreditTotals {
    /// Canonical unit identifier (e.g. `"kiro_credit"`).
    pub unit: String,
    /// Runs that recorded at least one credit portion in this unit.
    pub runs_with_credits: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<f64>,
    #[serde(default)]
    #[builder(default)]
    pub runs_with_main: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary: Option<f64>,
    #[serde(default)]
    #[builder(default)]
    pub runs_with_auxiliary: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated: Option<f64>,
    #[serde(default)]
    #[builder(default)]
    pub runs_with_delegated: u32,
}

impl ProviderCreditTotals {
    pub fn main_partial(&self) -> bool {
        self.runs_with_main > 0 && self.runs_with_main < self.runs_with_credits
    }

    pub fn auxiliary_partial(&self) -> bool {
        self.runs_with_auxiliary > 0 && self.runs_with_auxiliary < self.runs_with_credits
    }

    pub fn delegated_partial(&self) -> bool {
        self.runs_with_delegated > 0 && self.runs_with_delegated < self.runs_with_credits
    }
}

/// A USD figure derived from provider credits at a configured per-credit rate
/// (for example Kiro credits at the published overage price). This is a
/// derived, labelled view only: credits stay the stored unit, and the figure
/// is never treated as token list pricing or as billing truth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CreditUsdDerivation {
    /// Canonical credit unit identifier (e.g. `"kiro_credit"`).
    pub unit: String,
    /// Total recorded credits converted (all recorded portions summed).
    pub credits: f64,
    /// The USD per-credit rate applied.
    pub usd_per_credit: f64,
    /// `credits * usd_per_credit`.
    pub usd: f64,
}

impl CreditUsdDerivation {
    /// Human-readable label for derived views, e.g.
    /// `≈ $0.16 (4 credits at $0.04/credit)`.
    pub fn label(&self) -> String {
        format!(
            "≈ {} ({} credits at ${}/credit)",
            format_derived_usd(self.usd),
            format_compact_amount(self.credits),
            format_compact_amount(self.usd_per_credit),
        )
    }
}

fn format_compact_amount(value: f64) -> String {
    if !value.is_finite() {
        return "unknown".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let formatted = format!("{value:.6}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn format_derived_usd(usd: f64) -> String {
    if usd > 0.0 && usd < 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

/// How many runs folded into a measurement were intentionally unpriced under
/// a named cause when a USD estimate was requested (for example
/// `credit_billed_unpriced`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpricedCauseCount {
    pub cause: String,
    pub runs: u32,
}

/// Aggregate token/cost figures for a set of `work_runs` rows. Shared
/// shape used at every granularity — a single bucket, a task's
/// overall total, a report's grand total.
///
/// `runs_total == runs_measured + runs_unmeasured + runs_excluded_credit_billed`.
/// `runs_zero` is a subset of `runs_measured` (a measured run whose recorded
/// tokens happen to be exactly zero, e.g. a run that failed before calling a
/// model). A run is measured when any token category is present. Unmeasured and
/// credit-billed runs are excluded from token category sums and do not make a
/// measured category unknown. Provider credits are aggregated separately per
/// unit in `provider_credits` and are never combined with tokens or dollars.
/// A category is NULL when no run was measured, or when any measured run lacks
/// that category. `total_tokens` sums available categories on measured runs;
/// when `tokens_partial` is true it is a lower bound, not a complete total.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostMeasurement {
    /// Reasons recorded on runs without complete provider usage.
    #[serde(default)]
    #[builder(default)]
    pub usage_unavailable: Vec<String>,
    /// Totals are a lower bound when a measured run lacks a category.
    /// Unmeasured runs are counted in `runs_unmeasured` and
    /// `usage_unavailable` instead; they do not set this flag.
    #[serde(default)]
    #[builder(default)]
    pub tokens_partial: bool,
    /// `true` when at least one measured run folded into this total reports
    /// `input` inclusive of cache reads (`InputConvention::Gross`). The engine
    /// normalises Codex to net before summing and never sets this; the field
    /// lets clients of older engines label gross totals. A client should label such a
    /// figure `gross`; mixed gross and net totals are not comparable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub contains_gross: bool,
    /// Sum of recorded turn times, absent when no run reported timing.
    /// Coverage is independent of token measurement; missing runs never add zero.
    #[serde(default)]
    pub agent_active_ms: Option<i64>,
    /// Runs contributing to `agent_active_ms`, out of `runs_total`.
    #[serde(default)]
    #[builder(default)]
    pub runs_with_active_time: u32,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    /// `true` when at least one run folded into this measurement used
    /// a model with unverified rates or incomplete categories, meaning `estimated_usd`
    /// (when present) understates the true total. `false` when either
    /// every priced-eligible run had a known price, or no USD
    /// estimate was requested at all.
    pub estimated_usd_partial: bool,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Runs with at least one recorded token category — includes
    /// `runs_zero`, whose recorded tokens are all exactly zero.
    pub runs_measured: u32,
    pub runs_total: u32,
    /// Runs with no recorded token category — cost unknown, excluded
    /// from every sum in this measurement. Never conflated with a
    /// recorded-zero run.
    pub runs_unmeasured: u32,
    /// Runs whose tokens were recorded and are all exactly zero (a
    /// real, measured zero — e.g. a run that failed pre-model-call).
    pub runs_zero: u32,
    pub total_tokens: i64,
    /// USD estimate against the pricing table in the
    /// `boss-cost-pricing` crate. `None` unless the caller explicitly
    /// asked for one (`boss cost ... --usd`). Always labelled as an
    /// estimate in CLI output — never treated as billing truth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// Number of priced runs folded into this measurement whose non-zero
    /// cache-write tokens used the short-retention `cache_write` fallback
    /// rate (either because no 5m/1h split was recorded or because the model
    /// entry has no separate 1h rate). `0` when no USD estimate was requested
    /// or every non-zero cache write was priced at its own lifetime rate.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub unsplit_cache_write_runs: u32,
    /// Credit-billed runs (for example Kiro) folded into this measurement:
    /// excluded from every token total (never counted as zero tokens) and
    /// aggregated separately by unit in [`Self::provider_credits`].
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub runs_excluded_credit_billed: u32,
    /// Credit-only totals grouped by provider credit unit (e.g. `kiro_credit`).
    /// Distinct units are never summed together, and credits are never combined
    /// with tokens. When USD was requested, credit-derived dollars are also
    /// included in [`Self::estimated_usd`] and broken out here as a labelled,
    /// derived portion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub provider_credits: Vec<ProviderCreditTotals>,
    /// Portion of `estimated_usd` derived from provider credits at a configured
    /// per-credit rate. Derived view only, never billing truth. Empty when USD
    /// was not requested or no recorded credits were valued.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub credit_derived_usd: Vec<CreditUsdDerivation>,
    /// Named causes explaining runs deliberately left unpriced when a USD
    /// estimate was requested (e.g. `credit_billed_unpriced`). Empty when USD
    /// was not requested.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub unpriced_causes: Vec<UnpricedCauseCount>,
    /// Known tokens excluded from USD pricing. Unknown token counts are not
    /// in this numerator or total_tokens; None means pricing was not requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriced_tokens: Option<i64>,
    /// API-equivalent, proxy and context-tier disclosures for priced runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub pricing_notes: Vec<String>,
    /// Portion of `estimated_usd` that came from API-equivalent estimates for
    /// subscription drivers (Grok, Antigravity). Absent when no such run was
    /// priced. Does not imply billing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_estimated_usd: Option<f64>,
}

/// One labelled slice of a [`WindowCostReport`] breakdown (by
/// execution kind, model, reasoning mode, or effort level).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CostBucket {
    /// Grouping key for this slice, e.g. `"chore_implementation"` (kind),
    /// a model slug, `"standard"` (reasoning), `"medium"` (effort level),
    /// or `"(none)"` when the underlying column was NULL. Reasoning and
    /// effort labels reflect the work item's current setting because their
    /// historical per-run values are not recorded. Driver-effort buckets use
    /// `"none"` for a driver without a knob and `"unknown"` for a historical
    /// row whose launch value was not recorded.
    pub label: String,
    pub measurement: CostMeasurement,
}

/// Per-execution slice of a [`TaskCostReport`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutionCostRow {
    pub execution_id: String,
    pub kind: String,
    /// Distinct models observed across this execution's runs, sorted.
    /// Usually one entry; more than one means a retry ran under a
    /// different model.
    pub models: Vec<String>,
    pub status: String,
    pub measurement: CostMeasurement,
}

/// Output shape for `boss cost task <id>` — cost for one work item,
/// aggregated across every execution and run it has ever had, including
/// the review guides generated for its PR (their `ExecutionCostRow::kind`
/// is `pr_review_guide`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskCostReport {
    pub work_item_id: String,
    pub short_id: Option<i64>,
    pub by_execution: Vec<ExecutionCostRow>,
    pub generated_at_epoch_s: i64,
    pub name: String,
    pub overall: CostMeasurement,
    /// Distinct models observed on this task's runs that had no entry
    /// in the pricing table, present only when a USD estimate was
    /// requested. Empty otherwise.
    pub pricing_gaps: Vec<String>,
    /// Revision tasks whose executions are folded into `overall` and
    /// `by_execution`. Always `0` unless the request asked for revisions to be
    /// included.
    #[serde(default)]
    #[builder(default)]
    pub revisions_included: u32,
    /// Inclusive `created_at` of the oldest run in this report. A client uses
    /// this with [`Self::last_run_created_at_epoch_s`] to open Token Usage on a
    /// range that contains the item, instead of unfiltered all-history (whose
    /// task tree lists only the newest 5,000 runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_run_created_at_epoch_s: Option<i64>,
    /// Inclusive `created_at` of the newest run in this report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_created_at_epoch_s: Option<i64>,
}

/// Output shape for `boss cost window` — cost recorded in
/// `[since_epoch_s, until_epoch_s)`, broken down by the dimensions
/// that proved decision-relevant in practice: execution kind, model,
/// reasoning mode, effort level, and resolved driver effort.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct WindowCostReport {
    /// Current recorded PR outcome of each run's owning revision family.
    #[serde(default)]
    #[builder(default)]
    pub by_pr_outcome: Vec<CostBucket>,
    #[serde(default)]
    #[builder(default)]
    pub by_driver: Vec<CostBucket>,
    /// Priced share and measured token classes per driver. Counted whether or
    /// not a USD estimate was requested.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub driver_coverage: Vec<super::DriverUsageCoverage>,
    pub by_effort_level: Vec<CostBucket>,
    /// Spend by effort provenance (`effort_level`, `review_profile`,
    /// `driver_default`, `no_effort_knob`, `unknown`, ...).
    #[serde(default)]
    #[builder(default)]
    pub by_effort_source: Vec<CostBucket>,
    /// Spend by resolved driver-level reasoning effort (`low`, `high`,
    /// `xhigh`, `none`, `unknown`, ...).
    #[serde(default)]
    #[builder(default)]
    pub by_effort_value: Vec<CostBucket>,
    pub by_kind: Vec<CostBucket>,
    pub by_model: Vec<CostBucket>,
    pub by_reasoning: Vec<CostBucket>,
    /// The window's recorded tokens by the tool-call class that caused each
    /// model round. Adds up to the token total of `overall`.
    #[serde(default)]
    #[builder(default)]
    pub by_tool_class: crate::ToolClassBreakdown,
    /// Fixed boundary: 2026-07-27T09:23:00Z, before which no run has
    /// token data. Echoed back so a client doesn't have to hardcode it.
    pub capture_start_epoch_s: i64,
    pub generated_at_epoch_s: i64,
    pub overall: CostMeasurement,
    pub pricing_gaps: Vec<String>,
    pub since_epoch_s: i64,
    /// `true` when `since_epoch_s < capture_start_epoch_s` — part of
    /// the requested window predates token capture entirely, so
    /// `overall` (and every bucket) is a floor, not a complete total.
    pub spans_capture_boundary: bool,
    pub until_epoch_s: i64,
}

/// One row of `boss cost top` — a single run, identified well enough
/// to know what it was. `work_item_id`, `short_id` and `name` describe the
/// task the run's spend belongs to; for a review guide that is the task that
/// owns the PR. A run whose execution has no task (answer agent, automation
/// triage) carries what its execution is bound to as `work_item_id`, no
/// `short_id`, and the name `(no task)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostTopRow {
    #[serde(default)]
    #[builder(default)]
    pub tokens_partial: bool,
    pub execution_id: String,
    pub run_id: String,
    pub work_item_id: String,
    pub short_id: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub input_tokens: Option<i64>,
    pub kind: String,
    pub name: String,
    pub output_tokens: Option<i64>,
    pub status: String,
    pub total_tokens: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<String>,
    /// Resolved driver-level reasoning effort actually used for this run, or
    /// `"none"` when the driver has no effort knob. `None` means unknown.
    #[serde(default)]
    pub effort_source: Option<String>,
    #[serde(default)]
    pub effort_value: Option<String>,
    /// Driver slug the run's execution launched under (or resolved to when the
    /// launch tuple was empty); `None` when it was never recorded and could not
    /// be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// Per-run caveats from the same classifier the usage rows report uses
    /// (`subagents_excluded`, `synthetic_model`,
    /// `driver_not_recorded`, plus `tokens_partial` / `unsplit_cache_write`
    /// when they apply). Empty when none apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub caveats: Vec<crate::UsageCaveat>,
    /// How this run's driver reports `input`. `unknown` when the driver was
    /// not recorded and could not be resolved.
    #[serde(default, skip_serializing_if = "is_unknown_input_convention")]
    #[builder(default)]
    pub input_convention: crate::InputConvention,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// `true` when `estimated_usd` priced non-zero cache-write tokens at the
    /// short-retention `cache_write` fallback rate (Claude 5m / OpenAI 30m)
    /// rather than distinct lifetime rates.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub unsplit_cache_write: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_epoch_s: Option<i64>,
}

/// A coordinator session in a `boss cost top` window whose usage could not be
/// read. It is never ranked and never scored as zero: it is listed so the
/// missing coordinator is visible as unknown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostUnmeasuredCoordinatorRow {
    pub execution_id: String,
    /// Display name of the coordinator session.
    pub label: String,
    pub status: String,
    /// Why the usage is unknown, verbatim from capture.
    pub reason: Option<String>,
}

/// How many unmeasured runs of one execution kind a `boss cost top` window
/// excluded from its ranking.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnmeasuredKindCount {
    pub kind: String,
    pub count: u32,
}
/// One credit-billed run listed beside the token ranking in `boss cost top`.
/// Kept out of [`TopCostReport::rows`] so credits are never mixed with or
/// ranked alongside tokens.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostCreditTopRow {
    pub execution_id: String,
    pub run_id: String,
    pub work_item_id: String,
    pub short_id: Option<i64>,
    pub kind: String,
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<String>,
    #[serde(default)]
    pub effort_source: Option<String>,
    #[serde(default)]
    pub effort_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_credits: Option<RunProviderCredits>,
    /// Named cause explaining why no USD estimate is reported when USD was
    /// requested (e.g. `credit_billed_unpriced`, when no credit amount was
    /// recorded to value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriceable_cause: Option<String>,
    /// USD derived from this run's recorded credits at the configured rate.
    /// Derived view only, never billing truth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_derived_usd: Option<CreditUsdDerivation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub caveats: Vec<crate::UsageCaveat>,
}

/// Output shape for `boss cost top` — the highest-token-cost runs
/// recorded in `[since_epoch_s, until_epoch_s)`, ranked descending by
/// `total_tokens`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct TopCostReport {
    pub rows: Vec<CostTopRow>,
    /// Runs in the window with NULL token columns — they cannot be
    /// ranked by cost, so they are excluded from `rows` entirely
    /// rather than sorted as if they cost zero. Counted here so the
    /// omission is visible instead of silent.
    pub excluded_unmeasured_count: u32,
    /// Credit-billed runs (for example Kiro) in the window left out of the
    /// token ranking (`rows`) instead of being scored as zero tokens.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    #[builder(default)]
    pub excluded_credit_billed_count: u32,
    /// Top credit-billed runs ranked separately by recorded credit amount,
    /// capped at `limit`. Never combined with `rows`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub credit_rows: Vec<CostCreditTopRow>,
    /// `true` when more credit-billed runs matched the window than `limit`
    /// allowed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub credit_rows_truncated: bool,
    /// Credit-only totals across all credit-billed runs in the window, grouped
    /// by unit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub credit_totals: Vec<ProviderCreditTotals>,
    /// Coordinator sessions in the window whose usage is unknown (also
    /// counted in `excluded_unmeasured_count`), so an unreadable coordinator
    /// is shown as unknown rather than silently missing.
    #[serde(default)]
    #[builder(default)]
    pub unmeasured_coordinator: Vec<CostUnmeasuredCoordinatorRow>,
    /// `excluded_unmeasured_count` broken down by execution kind, so an
    /// unmeasured run (a review guide, say) is still identifiable by kind.
    /// Sorted by kind; counts sum to `excluded_unmeasured_count`.
    #[serde(default)]
    #[builder(default)]
    pub excluded_unmeasured_by_kind: Vec<UnmeasuredKindCount>,
    pub generated_at_epoch_s: i64,
    pub limit: u32,
    pub pricing_gaps: Vec<String>,
    /// Priced share and unpriced models per driver over the in-range runs.
    /// Counted whether or not a USD estimate was requested.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub driver_coverage: Vec<super::DriverUsageCoverage>,
    pub since_epoch_s: i64,
    /// `true` when more measured runs matched the window than `limit`
    /// allowed — `rows` is the top slice, not the full set.
    pub truncated: bool,
    pub until_epoch_s: i64,
}

/// The payload of [`crate::FrontendRequest::GetRunHistory`]: the window
/// (half-open on `work_runs.created_at` when both bounds are set) and
/// optional filters. Serialized flat beside the request's `type` tag.
/// Read-only; backs `boss runs list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct GetRunHistoryRequest {
    pub since_epoch_s: Option<i64>,
    pub until_epoch_s: Option<i64>,
    pub driver: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub work_item_id: Option<String>,
    pub limit: Option<u32>,
}

/// One row of `boss runs list` — a single `work_runs` row regardless of
/// whether token counts were recorded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunHistoryRow {
    pub execution_id: String,
    pub run_id: String,
    pub work_item_id: String,
    pub short_id: Option<i64>,
    pub created_at_epoch_s: i64,
    pub execution_status: String,
    pub kind: String,
    pub name: String,
    pub status: String,
    #[serde(default)]
    #[builder(default)]
    pub tokens_measured: bool,
    #[serde(default)]
    #[builder(default)]
    pub tokens_partial: bool,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    #[serde(default)]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_epoch_s: Option<i64>,
    pub input_tokens: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub input_convention: crate::InputConvention,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_epoch_s: Option<i64>,
    pub total_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_unavailable: Option<String>,
}

/// Output shape for `boss runs list` — every run matching the requested
/// window and filters, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunsListReport {
    pub rows: Vec<RunHistoryRow>,
    pub generated_at_epoch_s: i64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_filter: Option<String>,
}

/// Eligible Codex outcomes grouped by the original PR-family assignment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct SolArmReport {
    #[serde(default)]
    pub outcomes: Option<FamilyOutcomeMetrics>,
    #[serde(default)]
    #[builder(default)]
    pub by_driver: Vec<DriverOutcomes>,
    #[serde(default)]
    #[builder(default)]
    pub calls: super::CallStats,
    pub arm: String,
    pub ci_observed_prs: u64,
    pub first_attempt_ci_passes: u64,
    pub merged_prs: u64,
    /// Share of PR families that merged (`merged_prs / prs`); `None` when
    /// `prs == 0`.
    #[serde(default)]
    pub merge_rate: Option<f64>,
    pub prs: u64,
    pub review_findings: u64,
    pub revisions_before_merge: u64,
    pub merged_pr_cost: super::CostMeasurement,
    pub first_attempt_ci_pass_rate: Option<f64>,
    pub findings_per_pr: Option<f64>,
    pub revisions_per_merged_pr: Option<f64>,
    /// Mean tokens over merged families whose every run was measured; NULL
    /// when no merged family is fully measured.
    pub tokens_per_merged_pr: Option<f64>,
    /// Merged families left out of `tokens_per_merged_pr` because at least one
    /// of their runs has no token measurement.
    #[serde(default)]
    #[builder(default)]
    pub merged_prs_tokens_unmeasured: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SolComparisonReport {
    pub arms: Vec<SolArmReport>,
    pub notes: Vec<String>,
    /// Why excluded-family counts (`stopped`, `not_enrolled`, `not_recorded`,
    /// `mixed`) do not apply to the Sol comparison ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_not_applicable_reason: Option<String>,
}

/// One registered experiment and where it stands, a line of the experiment
/// listing `boss cost experiment` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentListEntry {
    pub key: String,
    /// What treatment does differently from control, in one or two sentences.
    /// Empty when the sending engine predates descriptions.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[builder(default)]
    pub description: String,
    /// `off`, `waiting`, `held`, `split` or `all`.
    ///
    /// `waiting` means the experiment is switched on but a flag it requires is
    /// not, so it resolves to off ([`Self::waiting_on`] names them). `held`
    /// means another experiment in the same lane runs instead
    /// ([`Self::held_by`] names it).
    pub state: String,
    /// The lane the experiment holds while it runs, if it has one.
    pub lane: Option<String>,
    /// Whether the experiment has a half-and-half split flag at all.
    pub splits: bool,
    /// Flags that must be on for the experiment to run.
    #[serde(default)]
    #[builder(default)]
    pub requires: Vec<String>,
    /// For `waiting`: the required flags that are off.
    #[serde(default)]
    #[builder(default)]
    pub waiting_on: Vec<String>,
    /// For `held`: the experiment that holds the lane.
    pub held_by: Option<String>,
    /// Driver slugs this experiment applies to; empty when all drivers apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub applicable_drivers: Vec<String>,
    /// Pipeline stage this experiment targets (`ExperimentFocus::primary_stage`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_stage: Option<String>,
    /// Human-readable run-level predicate label when the experiment targets a
    /// subset of runs within [`Self::primary_stage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_predicate_label: Option<String>,
}

impl ExperimentListEntry {
    /// Human-readable state label shared by `boss cost experiment` and
    /// `bossctl flags list|set|unset`.
    pub fn state_label(&self) -> String {
        match self.state.as_str() {
            "waiting" => format!("waiting on {}", self.waiting_on.join(", ")),
            "held" => format!("held by {}", self.held_by.as_deref().unwrap_or("another experiment")),
            other => other.to_owned(),
        }
    }
}

/// Per-run figures for an experiment's affected pipeline stage (narrowed by any
/// declared run-level predicate) across one arm or driver cohort.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct AffectedStageRunStats {
    /// The affected pipeline stage (`ExperimentOutcomes::primary_stage`).
    pub stage: String,
    /// Human-readable run-level predicate label when the experiment narrows
    /// the stage to a subset of runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate_label: Option<String>,
    /// Total runs matching the affected stage/predicate across qualifying
    /// families in this cohort (open and merged).
    pub runs: u64,
    /// Of [`Self::runs`], those with at least one recorded token category.
    pub runs_measured: u64,
    /// Of [`Self::runs`], launched token-billed runs with no recorded token
    /// data (excluded from mean and median, never priced as zero).
    pub runs_unmeasured: u64,
    /// Mean total tokens per measured affected run; `None` when
    /// `runs_measured == 0`.
    #[serde(default)]
    pub mean_tokens_per_run: Option<f64>,
    /// Median total tokens per measured affected run; `None` when
    /// `runs_measured == 0`.
    #[serde(default)]
    pub median_tokens_per_run: Option<f64>,
    /// Affected runs per qualifying family (`runs / qualifying_families`);
    /// `None` when `qualifying_families == 0`.
    #[serde(default)]
    pub runs_per_qualifying_family: Option<f64>,
    /// Of [`Self::runs`], measured runs whose model has no pricing-table
    /// entry (or is otherwise unpriceable). Never priced as zero.
    #[serde(default)]
    #[builder(default)]
    pub runs_unpriced: u64,
    /// Of [`Self::runs`], runs billed in provider credits. They have neither
    /// tokens nor a dollar price, and are in no token or cost figure.
    #[serde(default)]
    #[builder(default)]
    pub runs_credit_billed: u64,
    /// Of [`Self::runs`], runs that ended before an agent launched, so they
    /// called no model.
    #[serde(default)]
    #[builder(default)]
    pub runs_never_launched: u64,
    /// Of [`Self::runs`], measured runs that produced a pricing-table estimate.
    #[serde(default)]
    #[builder(default)]
    pub runs_priced: u64,
    /// Mean estimated USD per priced affected run; `None` when
    /// `runs_priced == 0`. API-equivalent list price, not billing.
    #[serde(default)]
    pub mean_estimated_usd_per_run: Option<f64>,
    /// Median estimated USD per priced affected run; `None` when
    /// `runs_priced == 0`.
    #[serde(default)]
    pub median_estimated_usd_per_run: Option<f64>,
}

/// Treatment-minus-control deltas for [`AffectedStageRunStats`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct AffectedStageRunDeltas {
    #[serde(default)]
    pub mean_tokens_per_run: Option<f64>,
    #[serde(default)]
    pub median_tokens_per_run: Option<f64>,
    #[serde(default)]
    pub runs_per_qualifying_family: Option<f64>,
    #[serde(default)]
    pub mean_estimated_usd_per_run: Option<f64>,
    #[serde(default)]
    pub median_estimated_usd_per_run: Option<f64>,
    /// Why the affected-stage estimated-cost deltas are withheld even when
    /// the family-count gate passed (too many unpriced affected-stage runs,
    /// or an arm has no priced affected-stage run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd_not_comparable_reason: Option<String>,
}

/// Escape signals of one arm or driver slice. Each rate has its own
/// denominator, because neither signal is measurable for every merged family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct EscapeOutcomes {
    /// Merged families with a readable post-merge review verdict.
    pub post_merge_reviewed_families: u64,
    /// Of those, families with a high or critical finding.
    pub post_merge_high_families: u64,
    /// High and critical post-merge findings over the reviewed families.
    pub post_merge_high_findings: u64,
    #[serde(default)]
    pub post_merge_high_family_rate: Option<f64>,
    /// Merged families whose seven-day window has closed and whose changed
    /// files are known.
    pub followup_observed_families: u64,
    /// Of those, families followed by a revert on the same files.
    pub followup_revert_families: u64,
    #[serde(default)]
    pub followup_revert_rate: Option<f64>,
    /// Of those observed, families followed by a change to the same files that
    /// needed a CI repair, which may have been its own pre-merge failure.
    pub followup_ci_repair_families: u64,
    #[serde(default)]
    pub followup_ci_repair_rate: Option<f64>,
    /// Merged families the follow-up signals cannot be read for yet or at all.
    pub followup_unmeasured_families: u64,
}

/// Treatment-minus-control escape rates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct EscapeOutcomeDeltas {
    #[serde(default)]
    pub post_merge_high_family_rate: Option<f64>,
    #[serde(default)]
    pub followup_revert_rate: Option<f64>,
    #[serde(default)]
    pub followup_ci_repair_rate: Option<f64>,
}

/// Tokens and estimated cost one pipeline stage spent over the merged families
/// of a set, up to their merge. The stages of a [`FamilyOutcomeMetrics`]
/// partition the same runs `tokens_per_merged_family` (and
/// `estimated_usd_per_merged_family`) averages, so their means sum to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct StageTokens {
    /// A `pipeline_stage` usage dimension value (`filed_work`,
    /// `pre_merge_review`, `review_supervisor`, `ci_fix_revision`, ...).
    pub stage: String,
    /// Tokens of the stage's runs, over the merged families with a complete
    /// token measurement (the families `tokens_per_merged_family` averages).
    pub total_tokens: u64,
    /// `total_tokens` over those families, counting a family that ran nothing
    /// in this stage as zero. Sums over the stages to the family mean.
    pub mean_tokens_per_merged_family: Option<f64>,
    /// Median of the stage's tokens over the same families, zero for a family
    /// that ran nothing in the stage. Medians do not add up across stages.
    pub median_tokens_per_merged_family: Option<f64>,
    /// Mean estimated USD of the stage's runs over fully priced merged
    /// families, counting a fully priced family that ran nothing in this
    /// stage as zero. Sums over the stages to
    /// [`FamilyOutcomeMetrics::estimated_usd_per_merged_family`].
    #[serde(default)]
    pub mean_estimated_usd_per_merged_family: Option<f64>,
    /// Median of the stage's estimated USD over the same fully priced merged
    /// families, zero for a family that ran nothing in the stage.
    #[serde(default)]
    pub median_estimated_usd_per_merged_family: Option<f64>,
}
/// Tokens one pre-merge review round spent over the merged families of a set
/// with a complete token measurement: its reviewers, and the revisions that
/// implemented its findings. A family that did not reach the round counts as
/// zero in the means.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewRoundTokens {
    pub round: crate::ReviewYieldPhase,
    pub review_tokens: u64,
    pub revision_tokens: u64,
    pub mean_review_tokens_per_merged_family: f64,
    pub mean_revision_tokens_per_merged_family: f64,
}

/// Outcome figures for one set of PR families: one arm, or one driver within
/// an arm. Every ratio and median is `None` when its denominator or sample is
/// empty, never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct FamilyOutcomeMetrics {
    /// Recorded closed-unmerged PRs; absent on older reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_unmerged_families: Option<u64>,
    /// Mean summed worker-run occupancy through merge, including all retries,
    /// revisions and CI fixes. Utility calls do not consume worker slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_slot_minutes_per_merged_family: Option<f64>,
    /// Merged families with complete recorded run-time coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_slot_measured_families: Option<u64>,
    /// PR families in the set (an open PR counts). When
    /// [`ExperimentOutcomes::reached_stage`] is `true`, this is the count of
    /// qualifying families; [`Self::enrolled_families`] records the total
    /// enrolled count before the restriction.
    pub families: u64,
    /// Total enrolled families in this arm/driver cohort before any
    /// reached-stage restriction. Present for experiment comparisons with a
    /// registered primary stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled_families: Option<u64>,
    /// Families in this arm/driver cohort that have at least one run in the
    /// experiment's affected stage (or matching its declared run-level
    /// predicate). Present for experiment comparisons with a registered primary
    /// stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualifying_families: Option<u64>,
    /// Per-run figures for the experiment's affected stage/predicate across
    /// qualifying families in this cohort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_stage_runs: Option<AffectedStageRunStats>,
    /// Families whose PR has merged.
    pub merged_families: u64,
    /// Share of families whose PR has merged (`merged_families / families`);
    /// `None` when `families == 0`.
    #[serde(default)]
    pub merge_rate: Option<f64>,
    /// Families whose first published head reached a terminal CI result.
    pub ci_observed_families: u64,
    /// Of those, the families whose first result was a pass.
    pub first_attempt_ci_passes: u64,
    /// Launched CI-fix loops (CI-fix revisions and `ci_remediation`
    /// executions) up to merge (or to now for an open PR), over every family.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_loops: u64,
    /// Revision work items launched before the merge, over merged families.
    pub revisions_before_merge: u64,
    /// Revision work items launched up to the merge (or to now for an open
    /// PR), over every family. Distinct from [`Self::revisions_before_merge`].
    #[serde(default)]
    #[builder(default)]
    pub revisions: u64,
    /// Pre-merge review batches started, over every family.
    pub review_batches: u64,
    /// Findings of the accepted automated review verdicts before the merge
    /// (all verdicts for an open PR), over every family.
    pub review_findings: u64,
    /// Informative post-merge review verdicts, over merged families.
    #[serde(default)]
    #[builder(default)]
    pub post_merge_reviews: u64,
    /// Findings reported by informative post-merge review verdicts, over merged families.
    #[serde(default)]
    #[builder(default)]
    pub post_merge_findings: u64,
    /// Follow-up tasks minted by post-merge reviews, over merged families.
    pub post_merge_followups: u64,
    /// Post-merge follow-up tasks confirmed real (merged or accepted as done), over merged families.
    #[serde(default)]
    #[builder(default)]
    pub post_merge_followups_confirmed: u64,
    /// Post-merge follow-up tasks rejected (archived or closed `no_changes_needed` without a PR), over merged families.
    #[serde(default)]
    #[builder(default)]
    pub post_merge_followups_rejected: u64,
    /// What reached main despite review, over merged families. Absent outside an
    /// experiment read, and on a report from an engine that does not measure it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escapes: Option<EscapeOutcomes>,
    /// Every recorded run of the merged families up to their merge.
    pub merged_cost: super::CostMeasurement,
    pub first_attempt_ci_pass_rate: Option<f64>,
    /// Mean CI-fix loops per family over every family; `None` when
    /// `families == 0`.
    #[serde(default)]
    pub ci_fix_loops_per_family: Option<f64>,
    /// Median CI-fix loops per family over every family; `None` when
    /// `families == 0`.
    #[serde(default)]
    pub median_ci_fix_loops_per_family: Option<f64>,
    /// Median seconds from a family's first launch (`opened_at`) to its merge
    /// (`merged_at`), over merged families with a valid non-negative duration.
    #[serde(default)]
    pub median_time_to_merge_secs: Option<f64>,
    /// Median seconds from a family's first launch (`opened_at`) to the first
    /// first moment the family was ready for review (`first_green_at`), over
    /// every family that reached one, merged or still open, with a valid
    /// non-negative duration. The review-ready flag is derived when the board is
    /// read and never stored, so the ledger stamps the first PR poll that sees
    /// the same conditions the flag requires: CI green on a head the family
    /// published, the root in review, no open revision, no block, a mergeable PR.
    #[serde(default)]
    pub median_time_to_ready_secs: Option<f64>,
    /// Mean revisions per family over every family (open and merged); distinct
    /// from [`Self::revisions_per_merged_pr`].
    #[serde(default)]
    pub revisions_per_family: Option<f64>,
    pub revisions_per_merged_pr: Option<f64>,
    pub review_batches_per_pr: Option<f64>,
    pub review_findings_per_pr: Option<f64>,
    /// Findings per informative accepted review verdict; absent when no review completed.
    #[serde(default)]
    pub review_findings_per_review: Option<f64>,
    pub post_merge_followups_per_merged_pr: Option<f64>,
    /// Findings per informative post-merge review verdict; absent when no post-merge review completed.
    #[serde(default)]
    pub post_merge_findings_per_review: Option<f64>,
    /// Confirmed (merged or accepted) post-merge follow-ups per merged PR.
    #[serde(default)]
    pub post_merge_followups_confirmed_per_merged_pr: Option<f64>,
    /// Rejected post-merge follow-ups per merged PR.
    #[serde(default)]
    pub post_merge_followups_rejected_per_merged_pr: Option<f64>,
    /// Mean tokens over merged families whose every run was measured; `None`
    /// when no merged family is fully measured.
    pub tokens_per_merged_family: Option<f64>,
    /// Median tokens over the same merged families as
    /// `tokens_per_merged_family`. Unlike the mean, one runaway family cannot
    /// move it; prefer it, or the trimmed mean, to read a treatment effect.
    #[serde(default)]
    pub median_tokens_per_merged_family: Option<f64>,
    /// Mean of the same figures after dropping the highest and lowest 10% of
    /// families (rounded down, so under ten families it is the plain mean).
    #[serde(default)]
    pub trimmed_mean_tokens_per_merged_family: Option<f64>,
    /// Tokens per merged family by pipeline stage, over the same families,
    /// ordered as the `pipeline_stage` dimension. Only the stages that ran at
    /// least one run appear; empty when no merged family is fully measured.
    #[serde(default)]
    #[builder(default)]
    pub stage_tokens: Vec<StageTokens>,
    /// Per pre-merge review round. Empty on a report from an engine that does
    /// not measure it, or with review-round cost attribution switched off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub review_round_tokens: Vec<ReviewRoundTokens>,
    /// Merged families left out of `tokens_per_merged_family` because at least
    /// one of their launched, token-billed runs has no token measurement.
    /// Families left out only because they used a credit-billed driver are in
    /// [`Self::merged_families_tokens_credit_billed`].
    #[serde(default)]
    #[builder(default)]
    pub merged_families_tokens_unmeasured: u64,
    /// Merged families left out of `tokens_per_merged_family` and the per-class
    /// token means only because they included a credit-billed (Kiro) run while
    /// every launched, token-billed run was measured. Together with the
    /// measured and unmeasured (and cache-creation not-provided) counts, this
    /// partitions `merged_families` even when a family also has a measured,
    /// unpriced run that keeps it in [`Self::merged_families_cost_unpriced`].
    #[serde(default)]
    #[builder(default)]
    pub merged_families_tokens_credit_billed: u64,
    /// Merged families whose only obstacle to a dollar cost is a run billed in
    /// provider credits (Kiro). Credits are never converted, so these families
    /// are in no cost mean, and they count neither for nor against the priced
    /// share. A family that also has an unpriced run counts in
    /// [`Self::merged_families_cost_unpriced`] instead; token-side credit
    /// exclusions are in [`Self::merged_families_tokens_credit_billed`].
    #[serde(default)]
    #[builder(default)]
    pub merged_families_credit_billed: u64,
    /// Mean output tokens over merged families whose every run was measured
    /// and reported `output_tokens`; `None` when none did (NULL is never zero).
    #[serde(default)]
    pub output_tokens_per_merged_family: Option<f64>,
    /// Merged families left out of `output_tokens_per_merged_family` because
    /// at least one of their runs was unmeasured or lacked `output_tokens`.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_output_tokens_unmeasured: u64,
    /// Mean cache-read tokens over merged families whose every run was
    /// measured and reported `cache_read_tokens`; `None` when none did (NULL
    /// is never zero).
    #[serde(default)]
    pub cache_read_tokens_per_merged_family: Option<f64>,
    /// Merged families left out of `cache_read_tokens_per_merged_family`
    /// because at least one of their runs was unmeasured or lacked
    /// `cache_read_tokens`.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_cache_read_tokens_unmeasured: u64,
    /// Mean input tokens over merged families whose every run was measured
    /// and reported `input_tokens`; `None` when none did (NULL is never zero).
    #[serde(default)]
    pub input_tokens_per_merged_family: Option<f64>,
    /// Merged families left out of `input_tokens_per_merged_family`.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_input_tokens_unmeasured: u64,
    /// Mean cache-creation tokens over merged families whose every run was
    /// measured and reported `cache_creation_tokens`; `None` when none did.
    #[serde(default)]
    pub cache_creation_tokens_per_merged_family: Option<f64>,
    /// Merged families left out of `cache_creation_tokens_per_merged_family`
    /// because a driver that reports the class did not record it.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_cache_creation_tokens_unmeasured: u64,
    /// Merged families left out of `cache_creation_tokens_per_merged_family`
    /// only because a driver they ran on does not report the class at all.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_cache_creation_tokens_not_provided: u64,
    /// Mean estimated USD over merged families whose every run was priced
    /// from that run's model and four token classes. `None` when no merged
    /// family is fully priced. API-equivalent list price, not billing.
    #[serde(default)]
    pub estimated_usd_per_merged_family: Option<f64>,
    /// Median of the same per-family estimates as
    /// [`Self::estimated_usd_per_merged_family`].
    #[serde(default)]
    pub median_estimated_usd_per_merged_family: Option<f64>,
    /// Trimmed mean of the same per-family estimates (highest and lowest
    /// 10% of families dropped, rounded down).
    #[serde(default)]
    pub trimmed_mean_estimated_usd_per_merged_family: Option<f64>,
    /// Merged families left out of the cost mean because at least one run
    /// was unpriceable (no pricing-table entry or otherwise unpriceable).
    /// Unmeasured families are counted in
    /// [`Self::merged_families_tokens_unmeasured`] instead.
    #[serde(default)]
    #[builder(default)]
    pub merged_families_cost_unpriced: u64,
    /// Measured runs in this cohort whose model produced a pricing-table
    /// estimate.
    #[serde(default)]
    #[builder(default)]
    pub priced_runs: u64,
    /// Measured runs in this cohort whose model has no pricing-table entry
    /// (or is otherwise unpriceable). Never priced as zero. Credit-billed runs
    /// are in [`Self::credit_billed_runs`] instead.
    #[serde(default)]
    #[builder(default)]
    pub unpriced_runs: u64,
    /// Runs in this cohort billed in provider credits, outside the priced share.
    #[serde(default)]
    #[builder(default)]
    pub credit_billed_runs: u64,
    /// Runs in this cohort that ended before an agent launched. They called no
    /// model, so they neither block nor add to any figure.
    #[serde(default)]
    #[builder(default)]
    pub never_launched_runs: u64,
    /// Mean tokens per measured CI-fix run (CI-fix revision runs and
    /// `ci_remediation` executions); `None` when no such run is measured.
    #[serde(default)]
    pub tokens_per_ci_fix_run: Option<f64>,
    /// Median elapsed seconds of completed pushed code repairs;
    /// `None` when none recorded a duration.
    #[serde(default)]
    pub median_ci_fix_wall_secs: Option<f64>,
    /// Share of pushed code repairs whose first terminal CI result was green;
    /// `None` when no result was observed.
    #[serde(default)]
    pub next_ci_green_rate: Option<f64>,
    /// Share of completed CI-fix diffs that only touched timeouts, budgets,
    /// or test tags. `None` when no complete diff was classified.
    #[serde(default)]
    pub ci_fix_bandaid_rate: Option<f64>,
    /// Repairs with a measured next-CI result (green-rate denominator).
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_attempts: u64,
    /// Repair diffs with a known suppression classification (rate denominator).
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_bandaid_measured: u64,
    /// Repair diffs whose suppression classification could not be measured.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_bandaid_unavailable: u64,
    /// Pushed repairs without an observed terminal next-CI result.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_unobserved: u64,
    /// Retrigger attempts excluded from code-repair outcomes.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_retriggers: u64,
    /// Rebase-only attempts excluded from code-repair outcomes.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_rebases: u64,
    /// Attempts without a repair push, excluded from code-repair outcomes.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_no_push: u64,
    /// Attempts launched in treatment with an immutable fallback snapshot.
    #[serde(default)]
    #[builder(default)]
    pub ci_fix_fallbacks: u64,
}

/// Treatment-minus-control deltas for each metric on [`FamilyOutcomeMetrics`].
///
/// Emitted on [`ExperimentOutcomes::deltas`] only when
/// [`ExperimentOutcomes::comparable`] is `true`. Each individual delta is
/// `None` when either arm's underlying figure is `None`. Note that the
/// comparability gate checks total families per arm, not the sample sizes of
/// merged-only metrics (`tokens_per_merged_family`, `revisions_per_merged_pr`,
/// `post_merge_followups_per_merged_pr`, `median_time_to_merge_secs`), so those
/// deltas may reflect fewer than `min_comparable_families` merged families.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentOutcomeDeltas {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_slot_minutes_per_merged_family: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escapes: Option<EscapeOutcomeDeltas>,
    #[serde(default)]
    pub merge_rate: Option<f64>,
    #[serde(default)]
    pub first_attempt_ci_pass_rate: Option<f64>,
    #[serde(default)]
    pub ci_fix_loops_per_family: Option<f64>,
    #[serde(default)]
    pub median_ci_fix_loops_per_family: Option<f64>,
    #[serde(default)]
    pub median_time_to_merge_secs: Option<f64>,
    #[serde(default)]
    pub median_time_to_ready_secs: Option<f64>,
    #[serde(default)]
    pub revisions_per_family: Option<f64>,
    #[serde(default)]
    pub revisions_per_merged_pr: Option<f64>,
    #[serde(default)]
    pub review_batches_per_pr: Option<f64>,
    #[serde(default)]
    pub review_findings_per_pr: Option<f64>,
    /// Findings per informative accepted review verdict; absent when no review completed.
    #[serde(default)]
    pub review_findings_per_review: Option<f64>,
    #[serde(default)]
    pub post_merge_followups_per_merged_pr: Option<f64>,
    /// Findings per informative post-merge review verdict delta; absent when either arm has no post-merge review.
    #[serde(default)]
    pub post_merge_findings_per_review: Option<f64>,
    /// Confirmed post-merge follow-ups per merged PR delta.
    #[serde(default)]
    pub post_merge_followups_confirmed_per_merged_pr: Option<f64>,
    /// Rejected post-merge follow-ups per merged PR delta.
    #[serde(default)]
    pub post_merge_followups_rejected_per_merged_pr: Option<f64>,
    #[serde(default)]
    pub tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub output_tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub cache_read_tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub input_tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub cache_creation_tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub estimated_usd_per_merged_family: Option<f64>,
    #[serde(default)]
    pub median_estimated_usd_per_merged_family: Option<f64>,
    #[serde(default)]
    pub trimmed_mean_estimated_usd_per_merged_family: Option<f64>,
    #[serde(default)]
    pub median_tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub trimmed_mean_tokens_per_merged_family: Option<f64>,
    /// Per-stage mean and median token deltas, the experiment's primary stage
    /// first (see [`ExperimentOutcomes::primary_stage`]), then the other stages
    /// either arm ran, in `pipeline_stage` order.
    #[serde(default)]
    #[builder(default)]
    pub stage_tokens: Vec<StageTokensDelta>,
    /// Treatment-minus-control per-run deltas for the experiment's affected
    /// stage/predicate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_stage_runs: Option<AffectedStageRunDeltas>,
    #[serde(default)]
    pub tokens_per_ci_fix_run: Option<f64>,
    #[serde(default)]
    pub median_ci_fix_wall_secs: Option<f64>,
    #[serde(default)]
    pub next_ci_green_rate: Option<f64>,
    #[serde(default)]
    pub ci_fix_bandaid_rate: Option<f64>,
}

/// Treatment-minus-control tokens and estimated cost per merged family for one
/// pipeline stage. A stage one arm never ran counts as zero in that arm; each
/// figure is `None` when an arm has no fully measured (or fully priced) merged
/// family, or when estimated cost is withheld as not comparable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageTokensDelta {
    pub stage: String,
    pub mean_tokens_per_merged_family: Option<f64>,
    pub median_tokens_per_merged_family: Option<f64>,
    #[serde(default)]
    pub mean_estimated_usd_per_merged_family: Option<f64>,
    #[serde(default)]
    pub median_estimated_usd_per_merged_family: Option<f64>,
}

/// Estimated share of one provider weekly allowance per merged family.
///
/// Built from the stored quota-weight calibration. The figure is an estimate
/// of percentage points of that allowance, never a provider reading, and is
/// omitted when the series is not calibrated or the arm has tokens in a class
/// the fit reports as having no tokens. One driver can have several weekly
/// allowances; each is its own line and they are never added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct QuotaShareLine {
    /// Driver slug of the runs this line measures, not the family's first
    /// launch driver: a quota pool is charged by whoever ran.
    pub driver: String,
    /// Provider-derived all-models mark carried from the stored series.
    #[serde(default)]
    #[builder(default)]
    pub covers_all_models: bool,
    /// Token classes left out because the driver does not record them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub excluded_classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_blocks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fitted_at_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    /// Why no number is shown. Present exactly when
    /// [`Self::percent_per_merged_family`] is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_calibrated_reason: Option<String>,
    /// Estimated percentage points of the weekly quota per merged family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_per_merged_family: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r_squared: Option<f64>,
    /// One standard error of [`Self::percent_per_merged_family`], from the
    /// stored weight covariance. Uncertainty in the weights only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard_error: Option<f64>,
}

/// Treatment-minus-control of one weekly allowance, using the difference of
/// the two token vectors and the same stored covariance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct QuotaShareDelta {
    pub driver: String,
    #[serde(default)]
    #[builder(default)]
    pub covers_all_models: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub excluded_classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_calibrated_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_per_merged_family: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard_error: Option<f64>,
}

/// Kiro credit share per merged family. Credits are never converted to tokens
/// and this line is never added to a token-metered provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct KiroQuotaShare {
    /// True when any Kiro run in the arm lacked recorded main credits, so
    /// [`Self::percent_per_merged_family`] is a floor.
    #[serde(default)]
    #[builder(default)]
    pub lower_bound: bool,
    /// Plan credits per billing period: the `kiro.credit_allowance` setting
    /// when set, otherwise the plan total Kiro last reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance_credits: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance_source: Option<super::KiroAllowanceSource>,
    /// Mean main credits per merged family as a percentage of the allowance.
    /// Absent when the allowance is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_per_merged_family: Option<f64>,
}

/// Treatment-minus-control of the Kiro credit share.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
pub struct KiroQuotaShareDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_comparable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_per_merged_family: Option<f64>,
}

/// [`FamilyOutcomeMetrics`] for the families whose first launched execution
/// ran on one driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverOutcomes {
    /// The driver slug, or `unknown` when the launch recorded none.
    pub driver: String,
    pub outcomes: FamilyOutcomeMetrics,
}

/// Treatment-versus-control comparability and deltas for the families whose
/// first launched execution ran on one driver. Applies the same
/// [`ExperimentOutcomes::min_comparable_families`] gate per driver cohort as
/// the overall comparison, so a thin cohort carries no deltas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverComparison {
    /// The driver slug, or `unknown` when the launch recorded none.
    pub driver: String,
    /// Whether both arms of this driver cohort meet the minimum family count.
    #[serde(default)]
    pub comparable: bool,
    /// Why `comparable` is `false`; `None` when comparable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_comparable_reason: Option<String>,
    /// Treatment-minus-control deltas; present only when `comparable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deltas: Option<ExperimentOutcomeDeltas>,
    /// Why the estimated-cost delta is withheld even when this driver
    /// cohort meets the family-count gate (too many unpriced runs, or no
    /// priced family). `None` when the cost delta is comparable or when
    /// the cohort itself is not comparable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd_not_comparable_reason: Option<String>,
}

/// One arm of an experiment, overall and by the driver of each family's first
/// launched execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmOutcomes {
    /// `treatment` or `control`; `all` when no experiment is selected.
    pub arm: String,
    pub outcomes: FamilyOutcomeMetrics,
    /// Sorted by driver slug.
    pub by_driver: Vec<DriverOutcomes>,
    /// Estimated weekly quota share per merged family, grouped by the driver
    /// of each run (not the family's first launch). One line per weekly
    /// allowance; never a total across allowances or providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_share: Vec<QuotaShareLine>,
    /// Kiro credit share per merged family. Absent when the arm has no Kiro
    /// run and no Kiro allowance was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_quota_share: Option<KiroQuotaShare>,
}

/// PR-family outcomes for one experiment, or for every family when none is
/// selected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentOutcomes {
    /// Independent execution-first-start cohort, attributed to actual execution
    /// drivers. Family outcomes below retain first-family-launch attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_durations: Option<super::ExperimentExecutionOutcomes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<super::ExperimentHealth>,
    /// The experiment read, or `None` for the all-families figure.
    pub experiment: Option<String>,
    /// [`ExperimentListEntry::description`] of the experiment read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_description: Option<String>,
    /// Launch and switch times of the experiment, independent of the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<super::ExperimentTiming>,
    /// Headline per-metric estimates: qualifying families when the experiment
    /// declares a qualifying condition, otherwise every enrolled family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readout: Option<super::ExperimentReadout>,
    /// Whole-family estimates, shown second; present only when [`Self::readout`]
    /// covers qualifying families.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_family_readout: Option<super::ExperimentReadout>,
    /// The pipeline stage the experiment is expected to move, from the
    /// experiment registry; `None` for the all-families figure or an unknown
    /// key. Its tokens delta leads [`ExperimentOutcomeDeltas::stage_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_stage: Option<String>,
    /// Human-readable label of the experiment's declared run-level predicate,
    /// when it narrows [`Self::primary_stage`] to a subset of runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_predicate_label: Option<String>,
    /// `true` when every metric, per-driver row, and the comparability gate
    /// were restricted to families that reached [`Self::primary_stage`] (or
    /// matched its declared run-level predicate).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub reached_stage: bool,
    /// Driver slugs this experiment applies to; empty when all drivers apply
    /// or no experiment is selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub applicable_drivers: Vec<String>,
    /// Inclusive lower bound on family first launch (`opened_at`), in Unix
    /// epoch seconds, when a window was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_s: Option<i64>,
    /// Exclusive upper bound on family first launch (`opened_at`), in Unix
    /// epoch seconds, when a window was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_s: Option<i64>,
    /// `treatment` then `control` for an experiment (both present even when
    /// empty); a single `all` arm when none is selected.
    #[builder(default)]
    pub arms: Vec<ArmOutcomes>,
    /// Families that recorded the experiment but not one arm throughout: another
    /// execution recorded the other arm, or recorded nothing for it. Left out of
    /// `arms`.
    #[builder(default)]
    pub mixed_families: u64,
    /// Families in which any execution recorded `stopped`. Left out of `arms`.
    #[builder(default)]
    pub stopped_families: u64,
    /// Families whose launched executions all recorded a valid arm set without
    /// this experiment. Left out of `arms`.
    #[serde(default)]
    #[builder(default)]
    pub not_enrolled_families: u64,
    /// Families that launched while this experiment was running, whose first
    /// launched execution ran on a driver outside the experiment's applicable
    /// drivers (or whose launches recorded `not_applicable`). Left out of
    /// `arms`.
    #[serde(default)]
    #[builder(default)]
    pub not_applicable_families: u64,
    /// Families in which no execution recorded this experiment and at least one
    /// launched execution had a missing or unreadable arm set (or no launched
    /// execution existed before merge). Left out of `arms`.
    #[serde(default)]
    #[builder(default)]
    pub not_recorded_families: u64,
    /// Whether both `treatment` and `control` meet
    /// [`Self::min_comparable_families`]. Always `false` when no experiment is
    /// selected.
    #[serde(default)]
    #[builder(default)]
    pub comparable: bool,
    /// Minimum PR families required in each arm before the experiment is
    /// considered comparable and [`Self::deltas`] is emitted.
    #[serde(default)]
    #[builder(default)]
    pub min_comparable_families: u64,
    /// Human-readable reason why [`Self::comparable`] is `false` when an
    /// experiment is selected (for example `"treatment has 2 families; need 15"`).
    /// `None` when comparable or when no experiment is selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_comparable_reason: Option<String>,
    /// Treatment-minus-control deltas for each metric. Present only when
    /// [`Self::comparable`] is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deltas: Option<ExperimentOutcomeDeltas>,
    /// Calendar date (`YYYY-MM-DD`) the pricing table was last sourced from
    /// published API list prices. Present on every experiment readout so
    /// the estimate can be labelled with the table version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_table_as_of: Option<String>,
    /// Why the estimated-cost delta is withheld even when the family-count
    /// gate passed: an arm's unpriced-run share or excluded merged-family
    /// share is above the small-share limit, or an arm has no fully priced
    /// merged family. `None` when the cost delta is comparable or when
    /// [`Self::comparable`] is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd_not_comparable_reason: Option<String>,
    /// Per-driver comparability and deltas, sorted by driver slug. Empty when
    /// no experiment is selected.
    #[serde(default)]
    #[builder(default)]
    pub by_driver: Vec<DriverComparison>,
    /// Treatment-minus-control estimated weekly quota share, one line per
    /// allowance. Never a total across allowances or providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub quota_share_deltas: Vec<QuotaShareDelta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_quota_share_delta: Option<KiroQuotaShareDelta>,
    #[builder(default)]
    pub notes: Vec<String>,
}

/// Reply to `boss cost experiment [<key>]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentOutcomesReport {
    /// Whether `token_experiments` is on. Off resolves every experiment to
    /// off, whatever the listing says about its own flag.
    pub master_switch_on: bool,
    /// Every registered experiment, in registration order.
    pub experiments: Vec<ExperimentListEntry>,
    /// The outcomes read: the named experiment's, or every family's.
    pub outcomes: ExperimentOutcomes,
}

/// Stored PR and review provenance for one run. Missing historical review
/// links stay unknown; they are never inferred from timing or averaged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostAttribution {
    /// merged / merged_unlanded / closed_unmerged / open / unknown / none;
    /// absent on older engines.
    pub pr_outcome: Option<String>,
    /// pre_merge_round_1 / pre_merge_round_2 / pre_merge_round_3_plus / post_merge.
    pub review_round: Option<crate::ReviewYieldPhase>,
    /// passed_gate / clean / findings; absent without an applied verdict.
    pub review_batch_outcome: Option<String>,
}

#[cfg(test)]
mod experiment_outcomes_wire_tests {
    use super::*;
    use crate::FrontendRequest;

    #[test]
    fn get_experiment_outcomes_defaults_optional_window_to_all_time() {
        let req: FrontendRequest = serde_json::from_str(r#"{"type":"get_experiment_outcomes"}"#).unwrap();
        assert!(
            matches!(
                req,
                FrontendRequest::GetExperimentOutcomes {
                    experiment: None,
                    since_epoch_s: None,
                    until_epoch_s: None,
                    reached_stage: false,
                }
            ),
            "unexpected request: {req:?}"
        );

        let windowed: FrontendRequest = serde_json::from_str(
            r#"{"type":"get_experiment_outcomes","experiment":"batched_search","since_epoch_s":100,"until_epoch_s":200,"reached_stage":true}"#,
        )
        .unwrap();
        match windowed {
            FrontendRequest::GetExperimentOutcomes {
                experiment,
                since_epoch_s,
                until_epoch_s,
                reached_stage,
            } => {
                assert_eq!(experiment.as_deref(), Some("batched_search"));
                assert_eq!(since_epoch_s, Some(100));
                assert_eq!(until_epoch_s, Some(200));
                assert!(reached_stage);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn experiment_outcomes_omits_deltas_when_not_comparable_and_round_trips_when_present() {
        let not_comparable = ExperimentOutcomes::builder()
            .experiment("alpha")
            .applicable_drivers(vec!["claude".to_owned()])
            .mixed_families(1)
            .stopped_families(2)
            .not_enrolled_families(3)
            .not_applicable_families(5)
            .not_recorded_families(4)
            .comparable(false)
            .min_comparable_families(15)
            .not_comparable_reason("treatment has 2 families; need 15")
            .build();
        let json = serde_json::to_value(&not_comparable).unwrap();
        assert!(json.get("deltas").is_none());
        assert!(json.get("since_epoch_s").is_none());
        assert!(json.get("until_epoch_s").is_none());
        assert_eq!(json["applicable_drivers"], serde_json::json!(["claude"]));
        assert_eq!(json["not_applicable_families"], 5);
        assert_eq!(json["not_comparable_reason"], "treatment has 2 families; need 15");
        assert_eq!(
            serde_json::from_value::<ExperimentOutcomes>(json).unwrap(),
            not_comparable
        );

        let comparable = ExperimentOutcomes::builder()
            .experiment("alpha")
            .since_epoch_s(100)
            .until_epoch_s(500)
            .comparable(true)
            .min_comparable_families(15)
            .deltas(
                ExperimentOutcomeDeltas::builder()
                    .merge_rate(0.1)
                    .first_attempt_ci_pass_rate(-0.05)
                    .ci_fix_loops_per_family(-0.5)
                    .median_ci_fix_loops_per_family(-1.0)
                    .median_time_to_merge_secs(-120.0)
                    .revisions_per_family(-0.2)
                    .revisions_per_merged_pr(-0.4)
                    .review_batches_per_pr(0.0)
                    .review_findings_per_pr(-1.0)
                    .post_merge_followups_per_merged_pr(-0.1)
                    .tokens_per_merged_family(-5000.0)
                    .output_tokens_per_merged_family(-1200.0)
                    .cache_read_tokens_per_merged_family(-3500.0)
                    .build(),
            )
            .build();
        let json = serde_json::to_value(&comparable).unwrap();
        assert!(json.get("not_comparable_reason").is_none());
        assert_eq!(json["since_epoch_s"], 100);
        assert_eq!(json["until_epoch_s"], 500);
        assert_eq!(json["deltas"]["merge_rate"], 0.1);
        assert_eq!(json["deltas"]["output_tokens_per_merged_family"], -1200.0);
        assert_eq!(json["deltas"]["cache_read_tokens_per_merged_family"], -3500.0);
        assert!(json.get("quota_share_deltas").is_none());
        assert!(json.get("kiro_quota_share_delta").is_none());
        assert_eq!(serde_json::from_value::<ExperimentOutcomes>(json).unwrap(), comparable);
    }

    #[test]
    fn quota_share_fields_round_trip_and_omit_when_empty() {
        let line = QuotaShareLine::builder()
            .driver("claude")
            .covers_all_models(true)
            .limit_id("weekly:all")
            .limit_label("Current week (all models)")
            .percent_per_merged_family(1.25)
            .standard_error(0.04)
            .fitted_at_epoch_s(1_800_000_000)
            .r_squared(0.91)
            .active_blocks(40)
            .excluded_classes(vec!["cache_creation".into()])
            .build();
        let json = serde_json::to_value(&line).unwrap();
        assert_eq!(json["driver"], "claude");
        assert_eq!(json["percent_per_merged_family"], 1.25);
        assert!(json.get("not_calibrated_reason").is_none());
        assert!(json.get("model_group").is_none());
        let back: QuotaShareLine = serde_json::from_value(json).unwrap();
        assert_eq!(back, line);

        let empty = ExperimentOutcomes::builder().build();
        let json = serde_json::to_value(&empty).unwrap();
        assert!(json.get("quota_share_deltas").is_none());
        assert!(json.get("kiro_quota_share_delta").is_none());
    }
    use serde_json::Value;

    fn sample_run_history_row() -> RunHistoryRow {
        RunHistoryRow::builder()
            .execution_id("exec_1")
            .run_id("run_1")
            .work_item_id("task_1")
            .created_at_epoch_s(100)
            .execution_status("completed")
            .kind("chore_implementation")
            .name("Fix cursor flicker")
            .status("failed")
            .build()
    }

    fn sample_top_row() -> CostTopRow {
        CostTopRow::builder()
            .execution_id("exec_1")
            .run_id("run_1")
            .work_item_id("task_1")
            .kind("chore_implementation")
            .name("Fix cursor flicker")
            .status("completed")
            .total_tokens(10)
            .build()
    }

    #[test]
    fn run_history_row_emits_driver_null_when_unrecorded() {
        let encoded = serde_json::to_value(sample_run_history_row()).unwrap();
        assert!(encoded.as_object().unwrap().contains_key("driver"));
        assert_eq!(encoded["driver"], Value::Null);
        let decoded: RunHistoryRow = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.driver, None);
    }

    #[test]
    fn cost_top_row_omits_driver_when_unrecorded() {
        let encoded = serde_json::to_value(sample_top_row()).unwrap();
        assert!(!encoded.as_object().unwrap().contains_key("driver"));
        let decoded: CostTopRow = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.driver, None);
    }
}

#[cfg(test)]
mod work_item_cost_wire_tests {
    use super::*;
    use crate::FrontendRequest;

    #[test]
    fn work_item_cost_request_defaults_to_the_items_own_executions() {
        let req: FrontendRequest =
            serde_json::from_str(r#"{"type":"get_work_item_cost_report","work_item_id":"task_1"}"#).unwrap();
        assert!(
            matches!(
                req,
                FrontendRequest::GetWorkItemCostReport {
                    estimate_usd: false,
                    include_revisions: false,
                    ..
                }
            ),
            "unexpected request: {req:?}"
        );

        let rolled_up: FrontendRequest = serde_json::from_str(
            r#"{"type":"get_work_item_cost_report","work_item_id":"task_1","estimate_usd":true,"include_revisions":true}"#,
        )
        .unwrap();
        assert!(
            matches!(
                rolled_up,
                FrontendRequest::GetWorkItemCostReport {
                    estimate_usd: true,
                    include_revisions: true,
                    ..
                }
            ),
            "unexpected request: {rolled_up:?}"
        );
    }

    #[test]
    fn task_report_from_an_older_engine_has_no_revisions_and_a_top_row_may_lack_a_driver() {
        let measurement = serde_json::to_value(
            CostMeasurement::builder()
                .agent_active_ms(0)
                .estimated_usd_partial(false)
                .runs_measured(0)
                .runs_total(0)
                .runs_unmeasured(0)
                .runs_zero(0)
                .total_tokens(0)
                .build(),
        )
        .unwrap();
        let report: TaskCostReport = serde_json::from_value(serde_json::json!({
            "work_item_id": "task_1",
            "short_id": null,
            "by_execution": [],
            "generated_at_epoch_s": 1,
            "name": "n",
            "overall": measurement,
            "pricing_gaps": [],
        }))
        .unwrap();
        assert_eq!(report.revisions_included, 0);
        assert!(!report.overall.contains_gross);
        assert!(report.first_run_created_at_epoch_s.is_none());
        assert!(report.last_run_created_at_epoch_s.is_none());

        let row = CostTopRow::builder()
            .execution_id("e")
            .run_id("r")
            .work_item_id("w")
            .kind("k")
            .name("n")
            .status("completed")
            .total_tokens(1)
            .build();
        let json = serde_json::to_value(&row).unwrap();
        assert!(
            json.get("driver").is_none(),
            "an unrecorded driver is omitted, not null"
        );
        assert!(
            json.get("caveats").is_none(),
            "no caveats are omitted, not an empty list"
        );
        assert!(
            json.get("input_convention").is_none(),
            "unknown convention is omitted, not serialized"
        );
        let with_driver = CostTopRow::builder()
            .execution_id("e")
            .run_id("r")
            .work_item_id("w")
            .kind("k")
            .name("n")
            .status("completed")
            .total_tokens(1)
            .driver("codex")
            .input_convention(crate::InputConvention::Gross)
            .caveats(vec![crate::UsageCaveat {
                code: "gross_input".into(),
                detail: None,
            }])
            .build();
        let with_driver_json = serde_json::to_value(&with_driver).unwrap();
        assert_eq!(with_driver_json["driver"], "codex");
        assert_eq!(with_driver_json["input_convention"], "gross");
        assert_eq!(with_driver_json["caveats"][0]["code"], "gross_input");
    }
}
