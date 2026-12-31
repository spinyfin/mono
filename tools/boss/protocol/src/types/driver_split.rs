//! Global driver traffic allocation: how ordinary dispatch is split between
//! the `grok`, `claude`, `codex`, `agy`, `agy-3p`, `kiro`, `bedrock`,
//! `openrouter` (DeepSeek V4.1 Flash), and `openrouter-ergo` (Amazon Ergo 1.0)
//! shares. The `openrouter` share applies only among the small coding tasks and
//! small revisions of implementation tasks that model qualifies for, while
//! `openrouter-ergo` takes the same work Bedrock is allowed.
//!
//! This generalises the earlier single "Codex percentage" (one integer, with
//! an implicit remainder falling through to whatever the row would otherwise
//! have used) into an explicit multi-way split. The modelling choice is
//! deliberate on three counts:
//!
//! 1. **Explicit integers, with no implied remainder or
//!    normalised weights.** An implied remainder makes the invariant invisible at
//!    the call site and makes the UI's "which of the others gives way?"
//!    question unanswerable without extra state. Normalised weights would
//!    quietly turn a typo (`50/50/50`) into a valid-looking allocation, which
//!    is exactly the silent-repair failure mode this must not have.
//!    [`DriverTrafficSplit::validate`] instead requires the shares to sum to
//!    exactly 100 and rejects anything else loudly.
//!
//! 2. **All-zero is rejected by the same rule that catches every other
//!    bad split** — it does not sum to 100 — so there is no separate
//!    "nowhere to dispatch" special case to forget. Up to *seven*
//!    shares may be zero; a zero share is a literally empty bucket (see
//!    [`DriverTrafficSplit::driver_for_bucket`]), not a very small one.
//!
//! 3. **The whole split is one value.** Persisting and transporting it as a
//!    single unit (one metadata row, one wire field) means an operator edit is
//!    one atomic write; a concurrent dispatch reading the allocation can never
//!    observe a half-applied edit that transits through an invalid state.

use crate::DRIVER_SLUG_KIRO;
use serde::{Deserialize, Serialize};

/// The drivers traffic allocation distributes between, in the order
/// they occupy the `[0, 100)` bucket line (see
/// [`DriverTrafficSplit::driver_for_bucket`]).
///
/// OpenRouter trial (DeepSeek V4.1 Flash). Its share is 0 by default and applies
/// only to automatic allocation of small coding tasks and small revisions of
/// implementation tasks; explicit pins work at any share.
pub const DRIVER_SLUG_OPENROUTER: &str = "openrouter";
pub const DRIVER_LABEL_OPENROUTER: &str = "OpenRouter";
/// OpenRouter Amazon Ergo 1.0 share. Its share is 0 by default and applies to
/// the same work Bedrock is allowed. Runs on the `openrouter` driver.
pub const DRIVER_SLUG_OPENROUTER_ERGO: &str = "openrouter-ergo";
pub const DRIVER_LABEL_OPENROUTER_ERGO: &str = "OpenRouter (Ergo)";
pub const DRIVER_SLUG_CODEX: &str = "codex";
pub const DRIVER_SLUG_CLAUDE: &str = "claude";
pub const DRIVER_SLUG_GROK: &str = "grok";
pub const DRIVER_SLUG_AGY: &str = "agy";
pub const DRIVER_SLUG_AGY_3P: &str = "agy-3p";
/// Codex CLI against Amazon Bedrock (Ergo). Pinnable and allocatable; zero share by default.
pub const DRIVER_SLUG_BEDROCK: &str = "bedrock";

/// Routing label, independent of the vendor's broader third-party quota bucket.
/// The macOS app generates its corresponding Swift constant from this source.
pub const DRIVER_LABEL_AGY_3P: &str = "Antigravity (Claude)";
pub const DRIVER_LABEL_BEDROCK: &str = "Bedrock";

/// `EngineHealthIssue.kind` for one exhausted or probe-held driver.
pub const DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND: &str = "driver_quota_exhausted";

/// Live Kiro-only credit-rate concurrency cap. Absent when Kiro is unlimited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiroConcurrencyLimit {
    /// Maximum concurrent Kiro executions the router will newly admit.
    pub limit: u32,
    /// Live Kiro claimed/running/waiting_human occupancy at this snapshot.
    pub occupancy: u32,
    /// Unix epoch seconds of the last credit-rate signal that lowered the cap.
    pub last_signal_epoch_s: i64,
    /// Unix epoch seconds when the cap next steps up if no signal arrives.
    pub next_increase_epoch_s: i64,
    /// Provider text from that last signal, clipped for display.
    pub last_signal: String,
}

/// Live Bedrock concurrency cap. Unlike Kiro, Bedrock is never unlimited, so
/// this is absent only when the `bedrock_concurrency_cap` kill switch is off
/// (or on payloads from engines that predate it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BedrockConcurrencyLimit {
    /// Maximum concurrent Bedrock executions the router will newly admit.
    pub limit: u32,
    /// Configured ceiling the adaptive limiter may step `limit` up to.
    pub max_limit: u32,
    /// Live Bedrock claimed/running/waiting_human occupancy at this snapshot.
    /// May exceed `limit` after a step-down: running workers are not stopped.
    pub occupancy: u32,
    /// Whether `bedrock_adaptive_concurrency` is on. Off pins `limit` to 1.
    pub adaptive_enabled: bool,
    /// Active seconds at the limit in the current window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_active_secs: Option<u64>,
    /// Admitted requests in the current window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_admitted_requests: Option<u64>,
    /// Throttled attempts in the current window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_throttled_attempts: Option<u64>,
    /// Required active seconds before evaluating the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_up_min_active_secs: Option<u64>,
    /// Required admitted requests before evaluating the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_up_min_admitted_requests: Option<u64>,
    /// Strict upper bound on throttled share in basis points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_up_max_throttled_bps: Option<u32>,
    /// Limit after the next successful window, clamped to the maximum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_limit: Option<u32>,
    /// Step-up progress as the engine words it, for every surface to show
    /// verbatim. Absent at the maximum, with adaptive concurrency off, and
    /// from older engines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_line: Option<String>,
    /// Unix epoch seconds of the last throttling storm or terminal 429.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_signal_epoch_s: Option<i64>,
    /// Evidence from that last signal, clipped for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_signal: Option<String>,
}

/// Default monthly dollar limit for Bedrock, in whole US dollars.
pub const DEFAULT_BEDROCK_MONTHLY_BUDGET_USD: u32 = 200;
/// Percentage of the monthly dollar limit at which the near-limit condition fires.
pub const BEDROCK_BUDGET_NEAR_LIMIT_PERCENT: u32 = 90;
pub const DEFAULT_OPENROUTER_WEEKLY_BUDGET_USD: u32 = 10;
pub const OPENROUTER_BUDGET_NEAR_LIMIT_PERCENT: u32 = 90;
/// One US dollar expressed in integer microdollars (`1_000_000` microusd = `$1.00`).
pub const MICROUSD_PER_USD: i64 = 1_000_000;

/// Status of the monthly Bedrock dollar limit, evaluated from list-price estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BedrockBudgetState {
    /// Estimated month-to-date spend is below 90% of the limit.
    Ok,
    /// Estimated month-to-date spend is at least 90% and below 100% of the limit.
    NearLimit,
    /// Estimated month-to-date spend has reached or exceeded the limit (including `$0`).
    LimitReached,
    /// Spend or limit cannot be established; new Bedrock launches fail closed.
    Unavailable,
}

impl BedrockBudgetState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NearLimit => "near_limit",
            Self::LimitReached => "limit_reached",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Live monthly Bedrock dollar limit and estimated spend snapshot.
///
/// Spend is an **estimate at API list price**, never the AWS bill. Integer
/// microdollars preserve exact `Eq` semantics and avoid floating-point drift
/// when summing runs or comparing against the configured limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BedrockMonthlyBudgetStatus {
    /// Current calendar month in the host's local time zone (`YYYY-MM`).
    pub month_key: String,
    /// Configured monthly limit in whole US dollars (`0` blocks all new launches).
    /// `None` only when the stored setting itself is unreadable (fails closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<u32>,
    /// Month-to-date estimated spend in microdollars (ceil-rounded per entry).
    /// `None` when no total can be computed (e.g. usage capture off or unreadable data).
    /// When `spend_incomplete` is true alongside `Some`, this is a known lower bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_microusd: Option<i64>,
    /// True when `spent_microusd` is missing or only a partial lower bound.
    #[serde(default)]
    #[builder(default)]
    pub spend_incomplete: bool,
    pub state: BedrockBudgetState,
    /// True when new Bedrock launches are currently blocked (`limit_reached` or `unavailable`).
    pub held: bool,
    /// Operator-facing explanation when held or near the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix epoch seconds when the current local calendar month resets (00:00 on the 1st of next month).
    pub resets_at_epoch_s: i64,
    /// Current-month launched Bedrock runs missing complete token usage.
    #[serde(default)]
    #[builder(default)]
    pub unmeasured_runs: u32,
    /// Distinct current-month Bedrock model ids missing from the pricing table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub unpriced_models: Vec<String>,
    /// Current-month Bedrock runs dated from `work_runs` timestamps because no
    /// per-month `bedrock_monthly_usage` rows existed for them.
    #[serde(default)]
    #[builder(default)]
    pub legacy_attributed_runs: u32,
}

impl BedrockMonthlyBudgetStatus {
    /// Estimated month-to-date spend in USD, when known (possibly partial if `spend_incomplete`).
    pub fn spent_usd(&self) -> Option<f64> {
        self.spent_microusd.map(|micro| micro as f64 / MICROUSD_PER_USD as f64)
    }

    /// Format a whole or fractional dollar figure for display (`$12.34`).
    pub fn format_microusd(microusd: i64) -> String {
        let negative = microusd < 0;
        let abs = microusd.unsigned_abs();
        let cents = abs.div_ceil(10_000);
        let dollars = cents / 100;
        let rem = cents % 100;
        if negative {
            format!("-${dollars}.{rem:02}")
        } else {
            format!("${dollars}.{rem:02}")
        }
    }

    /// One-line summary noting the list-price estimate disclaimer.
    pub fn summary(&self) -> String {
        let spend = match (self.spent_microusd, self.spend_incomplete) {
            (Some(micro), true) => format!("at least {}", Self::format_microusd(micro)),
            (Some(micro), false) => Self::format_microusd(micro),
            (None, _) => "unavailable".to_owned(),
        };
        let limit = self
            .limit_usd
            .map_or_else(|| "unreadable".to_owned(), |usd| format!("${usd}.00"));
        let state = match self.state {
            BedrockBudgetState::Ok => "",
            BedrockBudgetState::NearLimit => " — near limit",
            BedrockBudgetState::LimitReached => " — held (limit reached)",
            BedrockBudgetState::Unavailable => " — held (spend unavailable)",
        };
        format!(
            "{spend} / {limit} in {} (estimate at list price, not the AWS bill){state}",
            self.month_key
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterBudgetState {
    Ok,
    NearLimit,
    LimitReached,
    Unavailable,
}

impl OpenRouterBudgetState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NearLimit => "near_limit",
            Self::LimitReached => "limit_reached",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct OpenRouterWeeklyBudgetStatus {
    pub week_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_microusd: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_microusd: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_microusd: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_microusd: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub spend_incomplete: bool,
    pub state: OpenRouterBudgetState,
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub resets_at_epoch_s: i64,
    #[serde(default)]
    #[builder(default)]
    pub uncosted_runs: u32,
    #[serde(default)]
    #[builder(default)]
    pub unmeasured_runs: u32,
    /// Per-model breakdown of this week's OpenRouter spend. Empty on older payloads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub by_model: Vec<OpenRouterModelSpend>,
}

/// One OpenRouter model's share of the current week's spend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct OpenRouterModelSpend {
    /// Canonical OpenRouter model id (e.g. `deepseek/deepseek-v4.1-flash-1214`).
    pub model: String,
    /// Human-readable model name.
    pub display_name: String,
    pub spent_microusd: i64,
    pub reported_microusd: i64,
    pub estimated_microusd: i64,
    pub reserved_microusd: i64,
    #[serde(default)]
    #[builder(default)]
    pub uncosted_runs: u32,
    #[serde(default)]
    #[builder(default)]
    pub unmeasured_runs: u32,
}

/// Count of launches in a recent window that qualified for DeepSeek's small-coding share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRouterDeepSeekQualificationWindow {
    pub window_days: u32,
    pub qualified_launches: u32,
    pub total_launches: u32,
}

/// Recent request and throttling counts for one OpenRouter model and serving host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct OpenRouterHostThrottleStats {
    /// Canonical OpenRouter model id, or empty when older rows predate model attribution.
    pub model: String,
    /// Serving provider name reported by OpenRouter, or empty when unnamed (e.g. 429 before routing).
    pub serving_provider: String,
    pub requests: u64,
    pub throttled: u64,
    pub failed: u64,
    pub window_days: u32,
}

impl OpenRouterWeeklyBudgetStatus {
    pub fn format_microusd(microusd: i64) -> String {
        BedrockMonthlyBudgetStatus::format_microusd(microusd)
    }

    pub fn spent_usd(&self) -> Option<f64> {
        self.spent_microusd.map(|micro| micro as f64 / MICROUSD_PER_USD as f64)
    }

    pub fn estimated_usd(&self) -> Option<f64> {
        self.estimated_microusd
            .map(|micro| micro as f64 / MICROUSD_PER_USD as f64)
    }

    pub fn summary(&self) -> String {
        let spend = match (self.spent_microusd, self.spend_incomplete) {
            (Some(micro), true) => format!("at least {}", BedrockMonthlyBudgetStatus::format_microusd(micro)),
            (Some(micro), false) => BedrockMonthlyBudgetStatus::format_microusd(micro),
            (None, _) => "unavailable".to_owned(),
        };
        let limit = self
            .limit_usd
            .map_or_else(|| "unreadable".to_owned(), |usd| format!("${usd}.00"));
        let estimated = self.estimated_microusd.map_or_else(String::new, |micro| {
            format!(
                "; {} estimated at the dearest approved endpoint",
                BedrockMonthlyBudgetStatus::format_microusd(micro)
            )
        });
        let state = match self.state {
            OpenRouterBudgetState::Ok => "",
            OpenRouterBudgetState::NearLimit => " — near limit",
            OpenRouterBudgetState::LimitReached => " — held (limit reached)",
            OpenRouterBudgetState::Unavailable => " — held (spend unavailable)",
        };
        format!(
            "{spend} / {limit} in week of {} (OpenRouter-reported usage{estimated}; excludes the 5.5% card fee){state}",
            self.week_key
        )
    }
}

impl BedrockConcurrencyLimit {
    /// No free slot: unpinned work that hashes to Bedrock overflows to other
    /// eligible drivers, and pinned work waits.
    pub fn at_limit(&self) -> bool {
        self.occupancy >= self.limit
    }

    /// `1 / 1 active`, plus where new work goes when the cap is full.
    pub fn summary(&self) -> String {
        let active = format!("{} / {} active", self.occupancy, self.limit);
        if self.at_limit() {
            format!("{active} — overflow routed to eligible drivers")
        } else {
            active
        }
    }
}

/// The stored maximum for Bedrock's adaptive concurrency limit, as the
/// settings surfaces edit it. Reported even while the cap is off, when
/// [`BedrockConcurrencyLimit`] is absent. Set through
/// [`crate::FrontendRequest::SetBedrockMaxWorkers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BedrockMaxWorkersSetting {
    /// Largest value the live limit may step up to. Not the live limit.
    pub max_workers: u32,
    /// Largest `max_workers` the engine accepts; the smallest is 1.
    pub upper_bound: u32,
    /// Whether the `bedrock_concurrency_cap` kill switch is on. Off enforces
    /// no maximum until it is turned back on.
    pub cap_enabled: bool,
}

/// The stored maximum number of concurrent OpenRouter workers for one model,
/// as the settings surfaces edit it. DeepSeek is set through
/// [`crate::FrontendRequest::SetOpenRouterMaxWorkers`]; Ergo is set through
/// [`crate::FrontendRequest::SetOpenRouterErgoMaxWorkers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRouterMaxWorkersSetting {
    pub max_workers: u32,
    /// Largest `max_workers` the engine accepts; the smallest is 1.
    pub upper_bound: u32,
    /// Live workers currently holding a slot for this model. Absent on older payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupancy: Option<u32>,
}

/// Additive routing snapshot on [`crate::FrontendEvent::DriverTrafficSplitResult`].
/// Missing on older payloads; defaults keep those decoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverEffectiveRouting {
    /// Configured split renormalised over drivers that are still
    /// allocatable. `None` when every funded driver is exhausted or
    /// held for a probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<DriverTrafficSplit>,
    /// 0% shares and active quota / probe exclusions. Empty on older
    /// payloads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub exclusions: Vec<String>,
    /// True when no funded driver remains allocatable.
    #[serde(default, skip_serializing_if = "crate::types::common::is_false")]
    #[builder(default)]
    pub all_unavailable: bool,
    /// Present only while the Kiro credit-rate cap is active. Does not
    /// change configured shares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiro_concurrency: Option<KiroConcurrencyLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock_concurrency: Option<BedrockConcurrencyLimit>,
    /// Absent on payloads from engines that cannot set the maximum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock_max_workers: Option<BedrockMaxWorkersSetting>,
    /// Monthly Bedrock dollar limit and list-price spend snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedrock_budget: Option<BedrockMonthlyBudgetStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_budget: Option<OpenRouterWeeklyBudgetStatus>,
    /// Absent on payloads from engines that cannot set the maximum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_max_workers: Option<OpenRouterMaxWorkersSetting>,
    /// Separate worker maximum and occupancy for Amazon Ergo 1.0 on OpenRouter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_ergo_max_workers: Option<OpenRouterMaxWorkersSetting>,
    /// Recent qualification rate for DeepSeek's small-coding share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_deepseek_qualification: Option<OpenRouterDeepSeekQualificationWindow>,
    /// Recent OpenRouter throttling counts grouped by model and serving host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub openrouter_host_throttling: Vec<OpenRouterHostThrottleStats>,
    /// Per-driver short-window concurrency pacing state and reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub pacing: Vec<super::DriverPacingStatus>,
}

/// Default proxy base URL compiled into the Grok CLI.
pub const GROK_DEFAULT_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
/// Environment override used by the Grok CLI and its quota probe.
pub const GROK_BASE_URL_ENV: &str = "GROK_CLI_CHAT_PROXY_BASE_URL";

/// An nine-way allocation of eligible dispatch traffic. Shares are whole
/// percentage points and MUST sum to exactly 100 — see the module doc.
///
/// A share of **0 is off**: that driver receives no allocated work. Any
/// share above 0 is eligible in proportion to its share. Explicit per-item
/// or product pins still route to a driver at 0%. Older stored JSON may
/// still carry a `launch_enabled` object; it is ignored on decode. A stored
/// four-share object without `agy-3p` decodes with that share at 0.
///
/// [`Default`] is `claude = 100`, with `grok`, `codex`, `agy`, `agy-3p`, `kiro`, `bedrock`,
/// `openrouter`, and `openrouter-ergo` at zero. That is the behaviour-preserving state: `claude` is
/// `boss_engine_effort::ENGINE_DEFAULT_DRIVER`, so an engine that has never
/// had a split configured allocates exactly where it always did, and the
/// `agy` and `agy-3p` drivers receive no traffic until their configured
/// shares are explicitly increased.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverTrafficSplit {
    /// Share routed to the `claude` driver.
    pub claude: u8,
    /// Share routed to the `codex` driver.
    pub codex: u8,
    /// Share routed to the `grok` driver.
    pub grok: u8,
    /// Share routed to the `agy` (Antigravity Gemini) driver.
    pub agy: u8,
    /// Share routed to the `agy-3p` (Antigravity Claude) driver.
    /// Missing on stored four-share JSON; decode fills 0.
    #[serde(rename = "agy-3p", default)]
    pub agy_3p: u8,
    /// Missing legacy settings preserve zero Kiro allocation.
    #[serde(default)]
    #[builder(default)]
    pub kiro: u8,
    /// Bedrock is appended to preserve every legacy bucket at its default of 0%.
    #[serde(default)]
    #[builder(default)]
    pub bedrock: u8,
    /// Appended last so a 0% share leaves every existing assignment in place.
    /// Stored splits that predate it decode with 0.
    #[serde(default)]
    #[builder(default)]
    pub openrouter: u8,
    /// Amazon Ergo 1.0 on OpenRouter, appended last so a 0% share leaves every
    /// existing assignment in place. Stored splits that predate it decode with 0.
    #[serde(rename = "openrouter-ergo", default)]
    #[builder(default)]
    pub openrouter_ergo: u8,
}

impl Default for DriverTrafficSplit {
    fn default() -> Self {
        Self {
            claude: 100,
            codex: 0,
            grok: 0,
            agy: 0,
            agy_3p: 0,
            kiro: 0,
            bedrock: 0,
            openrouter: 0,
            openrouter_ergo: 0,
        }
    }
}

/// Why a proposed [`DriverTrafficSplit`] was refused. Surfaced verbatim to
/// the operator rather than repaired — see the module doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DriverTrafficSplitError {
    #[error(
        "driver traffic split must sum to exactly 100 (got {total}: grok={grok}, claude={claude}, codex={codex}, agy={agy}, agy-3p={agy_3p}, kiro={kiro}, bedrock={bedrock}, openrouter={openrouter}, openrouter-ergo={openrouter_ergo}); \
         up to eight shares may be 0, but the nine together allocate all eligible traffic"
    )]
    NotOneHundred {
        grok: u8,
        claude: u8,
        codex: u8,
        agy: u8,
        agy_3p: u8,
        kiro: u8,
        bedrock: u8,
        openrouter: u8,
        openrouter_ergo: u8,
        total: u16,
    },
}

impl DriverTrafficSplit {
    /// The drivers in bucket-line order, low to high. The UI renders shares
    /// in this order too, so the on-screen bar reads left-to-right as the
    /// same line the hash is compared against. A driver is only ever appended,
    /// so a new 0% share leaves every existing bucket assignment in place.
    pub const DRIVERS_IN_BUCKET_ORDER: [&'static str; 9] = [
        DRIVER_SLUG_CODEX,
        DRIVER_SLUG_CLAUDE,
        DRIVER_SLUG_GROK,
        DRIVER_SLUG_AGY,
        DRIVER_SLUG_AGY_3P,
        DRIVER_SLUG_KIRO,
        DRIVER_SLUG_BEDROCK,
        DRIVER_SLUG_OPENROUTER,
        DRIVER_SLUG_OPENROUTER_ERGO,
    ];

    /// Four-share constructor; `agy-3p` is 0. Existing call sites keep compiling.
    pub fn new(grok: u8, claude: u8, codex: u8, agy: u8) -> Self {
        Self {
            claude,
            codex,
            grok,
            agy,
            agy_3p: 0,
            kiro: 0,
            bedrock: 0,
            openrouter: 0,
            openrouter_ergo: 0,
        }
    }

    /// Five-share constructor, including a non-zero `agy-3p` share.
    pub fn with_agy_3p(grok: u8, claude: u8, codex: u8, agy: u8, agy_3p: u8) -> Self {
        Self {
            claude,
            codex,
            grok,
            agy,
            agy_3p,
            kiro: 0,
            bedrock: 0,
            openrouter: 0,
            openrouter_ergo: 0,
        }
    }

    /// Returns one `"{driver} excluded: 0% share"` line for each driver at
    /// 0%, regardless of work-kind eligibility. Use
    /// [`Self::zero_share_exclusions_among`] when eligibility has already
    /// narrowed the candidate set.
    pub fn zero_share_exclusions(&self) -> Vec<String> {
        Self::DRIVERS_IN_BUCKET_ORDER
            .into_iter()
            .filter(|driver| self.share_for(driver) == Some(0))
            .map(|driver| format!("{driver} excluded: 0% share"))
            .collect()
    }

    /// 0% exclusions among `eligible` only, so an error names the shares
    /// that actually removed a candidate rather than ineligible kinds.
    pub fn zero_share_exclusions_among(&self, eligible: &[&str]) -> Vec<String> {
        eligible
            .iter()
            .copied()
            .filter(|driver| self.share_for(driver) == Some(0))
            .map(|driver| format!("{driver} excluded: 0% share"))
            .collect()
    }

    /// Redistribute this split over `eligible` by cumulative flooring.
    /// Drivers outside `eligible` land at 0. A 0 share stays 0.
    pub fn renormalised_over(&self, eligible: &[&str]) -> Result<Self, EligibleAllocationError> {
        let mut result = Self::new(0, 0, 0, 0);
        let mut previous = 0;
        for (driver, end) in self.boundaries_over(eligible)? {
            let share = end - previous;
            match driver {
                DRIVER_SLUG_CLAUDE => result.claude = share,
                DRIVER_SLUG_CODEX => result.codex = share,
                DRIVER_SLUG_GROK => result.grok = share,
                DRIVER_SLUG_AGY => result.agy = share,
                DRIVER_SLUG_AGY_3P => result.agy_3p = share,
                DRIVER_SLUG_KIRO => result.kiro = share,
                DRIVER_SLUG_BEDROCK => result.bedrock = share,
                DRIVER_SLUG_OPENROUTER => result.openrouter = share,
                DRIVER_SLUG_OPENROUTER_ERGO => result.openrouter_ergo = share,
                _ => unreachable!(),
            }
            previous = end;
        }
        Ok(result)
    }

    /// Sum of the nine shares, in `u16` so a bad split (e.g. `100/100/100/100/100`)
    /// is reported at its real total instead of wrapping a `u8`.
    pub fn total(&self) -> u16 {
        u16::from(self.grok)
            + u16::from(self.claude)
            + u16::from(self.codex)
            + u16::from(self.agy)
            + u16::from(self.agy_3p)
            + u16::from(self.kiro)
            + u16::from(self.bedrock)
            + u16::from(self.openrouter)
            + u16::from(self.openrouter_ergo)
    }

    /// `Ok(())` only when the shares sum to exactly 100. Never repairs,
    /// clamps, or normalises — the caller is expected to propagate the error
    /// to whoever proposed the split.
    pub fn validate(&self) -> Result<(), DriverTrafficSplitError> {
        let total = self.total();
        if total == 100 {
            Ok(())
        } else {
            Err(DriverTrafficSplitError::NotOneHundred {
                grok: self.grok,
                claude: self.claude,
                codex: self.codex,
                agy: self.agy,
                agy_3p: self.agy_3p,
                kiro: self.kiro,
                bedrock: self.bedrock,
                openrouter: self.openrouter,
                openrouter_ergo: self.openrouter_ergo,
                total,
            })
        }
    }

    /// Which driver owns `bucket`, where `bucket` is a stable hash of a work
    /// item's id in `[0, 100)`.
    ///
    /// The line is laid out `codex | claude | grok | agy | agy-3p | kiro | bedrock | openrouter | openrouter-ergo`,
    /// low to high:
    ///
    /// - `[0, codex)` → `codex`
    /// - `[codex, codex + claude)` → `claude`
    /// - `[codex + claude, codex + claude + grok)` → `grok`
    /// - `[codex + claude + grok, codex + claude + grok + agy)` → `agy`
    /// - the next `agy_3p` buckets → `agy-3p`
    /// - then `kiro`, then `bedrock`, then `openrouter`
    /// - `[100 - openrouter_ergo, 100)` → `openrouter-ergo`
    ///
    /// Two properties fall out of half-open intervals on a sum-to-100 split
    /// and both are load-bearing:
    ///
    /// - **Zero is zero.** A share of 0 makes its interval empty, so that
    ///   driver is unreachable through allocation — not merely improbable.
    /// - **Changing one boundary only moves rows across that boundary.**
    ///   Raising `grok` at `claude`'s expense moves the `claude`/`grok` cut
    ///   and leaves every `codex`-allocated row where it was. Reassignment
    ///   when the split changes is expected and deliberate; the invariant is
    ///   "same row, same split, same answer", which holds because this is a
    ///   pure function of `bucket` and `self`.
    ///
    /// `codex` keeps the low end of the line so that a row already allocated
    /// under the superseded single-Codex-percentage scheme (which used
    /// `bucket < percentage`) keeps its answer under the equivalent split.
    pub fn driver_for_bucket(&self, bucket: u8) -> &'static str {
        if bucket < self.codex {
            DRIVER_SLUG_CODEX
        } else if u16::from(bucket) < u16::from(self.codex) + u16::from(self.claude) {
            DRIVER_SLUG_CLAUDE
        } else if u16::from(bucket) < u16::from(self.codex) + u16::from(self.claude) + u16::from(self.grok) {
            DRIVER_SLUG_GROK
        } else if u16::from(bucket)
            < u16::from(self.codex) + u16::from(self.claude) + u16::from(self.grok) + u16::from(self.agy)
        {
            DRIVER_SLUG_AGY
        } else if u16::from(bucket)
            < self.total()
                - u16::from(self.kiro)
                - u16::from(self.bedrock)
                - u16::from(self.openrouter)
                - u16::from(self.openrouter_ergo)
        {
            DRIVER_SLUG_AGY_3P
        } else if u16::from(bucket)
            < self.total() - u16::from(self.bedrock) - u16::from(self.openrouter) - u16::from(self.openrouter_ergo)
        {
            DRIVER_SLUG_KIRO
        } else if u16::from(bucket) < self.total() - u16::from(self.openrouter) - u16::from(self.openrouter_ergo) {
            DRIVER_SLUG_BEDROCK
        } else if u16::from(bucket) < self.total() - u16::from(self.openrouter_ergo) {
            DRIVER_SLUG_OPENROUTER
        } else {
            DRIVER_SLUG_OPENROUTER_ERGO
        }
    }

    /// The share currently allocated to `driver`, or `None` for a slug this
    /// split does not cover.
    pub fn share_for(&self, driver: &str) -> Option<u8> {
        match driver {
            DRIVER_SLUG_CODEX => Some(self.codex),
            DRIVER_SLUG_CLAUDE => Some(self.claude),
            DRIVER_SLUG_GROK => Some(self.grok),
            DRIVER_SLUG_AGY => Some(self.agy),
            DRIVER_SLUG_AGY_3P => Some(self.agy_3p),
            DRIVER_SLUG_KIRO => Some(self.kiro),
            DRIVER_SLUG_BEDROCK => Some(self.bedrock),
            DRIVER_SLUG_OPENROUTER => Some(self.openrouter),
            DRIVER_SLUG_OPENROUTER_ERGO => Some(self.openrouter_ergo),
            _ => None,
        }
    }

    /// Which eligible driver owns `bucket` once this split is renormalised
    /// over `eligible`.
    ///
    /// **The rule: proportional, by cumulative flooring.** Each eligible
    /// driver keeps its configured share *relative to the other eligible
    /// ones* — the operator's proportions are preserved as far as they can
    /// be inside the subset, so restricting `20/50/30` to `{codex, claude}`
    /// yields `28/72`, not `50/50` and not `20/50` with 30 points stranded.
    /// The arithmetic is integer-only: the boundary after the *i*th eligible
    /// driver is `floor(cumulative_i * 100 / eligible_total)`, and each
    /// driver's share is the difference between consecutive boundaries (see
    /// [`Self::boundaries_over`]). That gives four properties this must have:
    ///
    /// - **Exact partition.** Consecutive differences of a monotone sequence
    ///   ending at exactly 100 leave no gap and no overlap, so every bucket
    ///   in `[0, 100)` still lands on exactly one driver — no rounding
    ///   fudge, no leftover point handed to an arbitrary driver.
    /// - **Zero stays zero.** A 0 share contributes nothing to the running
    ///   total, so its two boundaries coincide and its interval is empty.
    ///   Renormalisation can never resurrect a driver the operator switched
    ///   off, which is the whole reason it is not "spread the shortfall
    ///   evenly".
    /// - **Bounded distortion.** Cumulative flooring gives each driver either
    ///   the floor or the ceiling of its exact proportional share, never
    ///   further off; the sub-point residue lands on whichever eligible
    ///   driver the flooring happens to favour, deterministically.
    /// - **Determinism.** A pure function of `self` and `eligible`: same
    ///   split, same eligible set, same answer, every time.
    ///
    /// This is the allocation primitive: `bucket` is a stable hash of a work
    /// item's id in `[0, 100)`, and the answer is the driver that item goes
    /// to. It is a strict generalisation of [`Self::driver_for_bucket`] —
    /// with every driver eligible the two agree bucket-for-bucket, because
    /// the eligible total is then 100 and every boundary is already integral.
    ///
    /// A driver **outside** `eligible` can never be returned. That is the
    /// hard invariant: allocating a row to a driver that cannot satisfy its
    /// kind's contract strands the row, so the restriction is applied to the
    /// bucket line itself rather than checked afterwards.
    pub fn driver_for_bucket_among(
        &self,
        bucket: u8,
        eligible: &[&str],
    ) -> Result<&'static str, EligibleAllocationError> {
        for (driver, end) in self.boundaries_over(eligible)? {
            if bucket < end {
                return Ok(driver);
            }
        }
        // Unreachable: `boundaries_over` ends at exactly 100 and `bucket` is
        // in `[0, 100)`. Expressed as an error rather than a panic or a
        // silent default so a future change to the boundary arithmetic that
        // broke the partition would surface as a loud dispatch failure.
        Err(EligibleAllocationError::BucketOutOfRange { bucket })
    }

    /// Half-open interval ends (exclusive) for each eligible driver, in
    /// bucket-line order, ending at exactly 100.
    ///
    /// Unrecognised slugs in `eligible` are ignored (this split covers
    /// exactly the drivers in [`Self::DRIVERS_IN_BUCKET_ORDER`]); duplicates are collapsed, and the order of
    /// `eligible` does not matter — the result is always in
    /// [`Self::DRIVERS_IN_BUCKET_ORDER`].
    ///
    /// Errors rather than repairing when the restriction leaves nothing to
    /// allocate: see [`EligibleAllocationError`].
    fn boundaries_over(&self, eligible: &[&str]) -> Result<Vec<(&'static str, u8)>, EligibleAllocationError> {
        let kept: Vec<(&'static str, u8)> = Self::DRIVERS_IN_BUCKET_ORDER
            .into_iter()
            .filter(|driver| eligible.contains(driver))
            .map(|driver| {
                let share = self
                    .share_for(driver)
                    .expect("DRIVERS_IN_BUCKET_ORDER names exactly the drivers share_for covers");
                (driver, share)
            })
            .collect();
        if kept.is_empty() {
            return Err(EligibleAllocationError::NoEligibleDriver);
        }
        let total: u32 = kept.iter().map(|(_, share)| u32::from(*share)).sum();
        if total == 0 {
            return Err(EligibleAllocationError::EveryEligibleDriverAtZero {
                eligible: kept.iter().map(|(driver, _)| *driver).collect(),
                split: *self,
            });
        }
        let mut cumulative = 0u32;
        Ok(kept
            .into_iter()
            .map(|(driver, share)| {
                cumulative += u32::from(share);
                // `cumulative <= total`, so this is in `[0, 100]`, and the
                // last entry is exactly 100.
                (driver, (cumulative * 100 / total) as u8)
            })
            .collect())
    }
}

/// Why a [`DriverTrafficSplit`] could not allocate a work item restricted to
/// a set of eligible drivers.
///
/// Both real variants are deliberately errors rather than a fallback to the
/// engine default driver. Allocation exists to route work to a driver that
/// can actually run it; when nothing eligible has any share, quietly routing
/// to the default would either strand the row on a driver its kind refuses
/// or silently overrule an operator who set that driver's share to 0. Zero
/// means zero, so the honest outcome is a loud failure the operator can fix
/// by changing the split (or by declaring the driver eligible for the kind).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EligibleAllocationError {
    #[error(
        "no driver is eligible for this work item: the eligible set is empty (or names only drivers \
         the traffic split does not cover), so there is nothing to allocate to"
    )]
    NoEligibleDriver,
    #[error(
        "every driver eligible for this work item holds a 0 share ({}): the split is \
         grok={}, claude={}, codex={}, agy={}, agy-3p={}, kiro={}, bedrock={}, openrouter={}, openrouter-ergo={} — raise one of the eligible drivers' shares, or make an \
         already-funded driver eligible for this kind",
        .eligible.join(", "),
        .split.grok,
        .split.claude,
        .split.codex,
        .split.agy,
        .split.agy_3p,
        .split.kiro,
        .split.bedrock,
        .split.openrouter,
        .split.openrouter_ergo,
    )]
    EveryEligibleDriverAtZero {
        eligible: Vec<&'static str>,
        split: DriverTrafficSplit,
    },
    #[error("bucket {bucket} is outside the [0, 100) bucket line")]
    BucketOutOfRange { bucket: u8 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_six_share_json_preserves_every_bucket_and_bedrock_owns_only_the_appended_interval() {
        let legacy: DriverTrafficSplit =
            serde_json::from_str(r#"{"codex":30,"claude":20,"grok":10,"agy":15,"agy-3p":15,"kiro":10}"#).unwrap();
        assert_eq!(legacy.bedrock, 0);
        assert_eq!(DriverTrafficSplit::default().bedrock, 0);
        let funded = DriverTrafficSplit {
            kiro: 5,
            bedrock: 5,
            ..legacy
        };
        funded.validate().unwrap();
        assert_eq!(
            serde_json::from_value::<DriverTrafficSplit>(serde_json::to_value(funded).unwrap()).unwrap(),
            funded
        );
        for bucket in 0..100 {
            let expected = match bucket {
                0..30 => DRIVER_SLUG_CODEX,
                30..50 => DRIVER_SLUG_CLAUDE,
                50..60 => DRIVER_SLUG_GROK,
                60..75 => DRIVER_SLUG_AGY,
                75..90 => DRIVER_SLUG_AGY_3P,
                _ => DRIVER_SLUG_KIRO,
            };
            assert_eq!(legacy.driver_for_bucket(bucket), expected);
            assert_eq!(
                funded.driver_for_bucket(bucket),
                if bucket >= 95 { DRIVER_SLUG_BEDROCK } else { expected }
            );
            assert_eq!(
                funded
                    .driver_for_bucket_among(bucket, &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER)
                    .unwrap(),
                funded.driver_for_bucket(bucket)
            );
        }
        assert_eq!(
            funded
                .renormalised_over(&[DRIVER_SLUG_KIRO, DRIVER_SLUG_BEDROCK])
                .unwrap()
                .bedrock,
            50
        );
    }

    #[test]
    fn stored_split_without_openrouter_decodes_at_zero_and_keeps_every_assignment() {
        let stored: DriverTrafficSplit =
            serde_json::from_str(r#"{"codex":20,"claude":20,"grok":10,"agy":15,"agy-3p":15,"kiro":10,"bedrock":10}"#)
                .unwrap();
        assert_eq!(stored.openrouter, 0);
        assert_eq!(DriverTrafficSplit::default().openrouter, 0);
        let without: Vec<&str> = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
            .into_iter()
            .filter(|driver| *driver != DRIVER_SLUG_OPENROUTER && *driver != DRIVER_SLUG_OPENROUTER_ERGO)
            .collect();
        for bucket in 0..100 {
            let among_others = stored.driver_for_bucket_among(bucket, &without).unwrap();
            assert_eq!(stored.driver_for_bucket(bucket), among_others);
            assert_eq!(
                stored
                    .driver_for_bucket_among(bucket, &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER)
                    .unwrap(),
                among_others
            );
        }
        let funded = DriverTrafficSplit {
            bedrock: 5,
            openrouter: 5,
            ..stored
        };
        funded.validate().unwrap();
        for bucket in 0..100 {
            assert_eq!(
                funded.driver_for_bucket(bucket),
                if bucket >= 95 {
                    DRIVER_SLUG_OPENROUTER
                } else {
                    stored.driver_for_bucket(bucket)
                }
            );
        }
        assert_eq!(
            funded
                .renormalised_over(&[DRIVER_SLUG_BEDROCK, DRIVER_SLUG_OPENROUTER])
                .unwrap()
                .openrouter,
            50
        );
    }

    #[test]
    fn kiro_defaults_preserve_legacy_buckets_and_extreme_shares_do_not_overflow() {
        let legacy = DriverTrafficSplit::with_agy_3p(10, 20, 30, 25, 15);
        let mut raw = serde_json::to_value(legacy).unwrap();
        raw.as_object_mut().unwrap().remove("kiro");
        let decoded: DriverTrafficSplit = serde_json::from_value(raw).unwrap();
        assert_eq!(decoded, legacy);
        assert_eq!(decoded.kiro, 0);
        for bucket in 0..100 {
            let expected = match bucket {
                0..30 => DRIVER_SLUG_CODEX,
                30..50 => DRIVER_SLUG_CLAUDE,
                50..60 => DRIVER_SLUG_GROK,
                60..85 => DRIVER_SLUG_AGY,
                _ => DRIVER_SLUG_AGY_3P,
            };
            assert_eq!(decoded.driver_for_bucket(bucket), expected);
        }
        let extreme = DriverTrafficSplit {
            kiro: u8::MAX,
            bedrock: u8::MAX,
            ..DriverTrafficSplit::with_agy_3p(255, 255, 255, 255, 255)
        };
        assert_eq!(extreme.total(), 1785);
        assert!(extreme.validate().is_err());
        let normalized = extreme
            .renormalised_over(&DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER)
            .unwrap();
        normalized.validate().unwrap();
        assert_eq!(normalized.bedrock, 15);
        for bucket in 0..100 {
            assert_eq!(extreme.driver_for_bucket(bucket), DRIVER_SLUG_CODEX);
        }
    }

    #[test]
    fn zero_share_is_the_off_gate_and_legacy_launch_enabled_is_ignored() {
        let split: DriverTrafficSplit = serde_json::from_str(
            r#"{"grok":35,"claude":10,"codex":20,"agy":35,"launch_enabled":{"claude":true,"codex":true,"grok":true,"agy":false}}"#,
        )
        .unwrap();
        assert_eq!(split, DriverTrafficSplit::new(35, 10, 20, 35));
        assert_eq!(
            split.zero_share_exclusions(),
            [
                "agy-3p excluded: 0% share",
                "kiro excluded: 0% share",
                "bedrock excluded: 0% share",
                "openrouter excluded: 0% share",
                "openrouter-ergo excluded: 0% share"
            ]
        );
        let folded = split
            .renormalised_over(&[DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK])
            .unwrap();
        assert_eq!((folded.codex, folded.claude, folded.grok, folded.agy), (30, 16, 54, 0));
        assert_eq!(
            folded.zero_share_exclusions(),
            [
                "agy excluded: 0% share",
                "agy-3p excluded: 0% share",
                "kiro excluded: 0% share",
                "bedrock excluded: 0% share",
                "openrouter excluded: 0% share",
                "openrouter-ergo excluded: 0% share"
            ]
        );
        assert_eq!(
            folded.zero_share_exclusions_among(&[DRIVER_SLUG_AGY, DRIVER_SLUG_CLAUDE]),
            ["agy excluded: 0% share"]
        );
        let encoded = serde_json::to_string(&split).unwrap();
        assert!(!encoded.contains("launch_enabled"), "{encoded}");
        assert_eq!(serde_json::from_str::<DriverTrafficSplit>(&encoded).unwrap(), split);
        assert!(
            DriverTrafficSplit::new(0, 0, 0, 100)
                .renormalised_over(&[DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK])
                .is_err()
        );
    }

    /// `(driver, share)` pairs, derived from `boundaries_over`'s cumulative
    /// ends via consecutive differences. Test-only: nothing in production
    /// needs the per-driver share rather than the raw boundary line, so
    /// there is no `pub` method for this on [`DriverTrafficSplit`] itself.
    fn shares_over(
        split: &DriverTrafficSplit,
        eligible: &[&str],
    ) -> Result<Vec<(&'static str, u8)>, EligibleAllocationError> {
        let boundaries = split.boundaries_over(eligible)?;
        let mut shares = Vec::with_capacity(boundaries.len());
        let mut prev = 0u8;
        for (driver, end) in boundaries {
            shares.push((driver, end - prev));
            prev = end;
        }
        Ok(shares)
    }

    #[test]
    fn default_is_all_claude() {
        let split = DriverTrafficSplit::default();
        assert_eq!(split, DriverTrafficSplit::new(0, 100, 0, 0));
        assert_eq!(split.agy, 0, "Antigravity Gemini must receive no traffic by default");
        assert_eq!(split.agy_3p, 0, "Antigravity Claude must receive no traffic by default");
        split.validate().unwrap();
    }

    #[test]
    fn validate_rejects_sums_other_than_one_hundred() {
        for split in [
            DriverTrafficSplit::new(0, 0, 0, 0),
            DriverTrafficSplit::new(50, 50, 50, 0),
            DriverTrafficSplit::new(1, 1, 1, 0),
            DriverTrafficSplit::new(0, 99, 0, 0),
            DriverTrafficSplit::new(0, 101, 0, 0),
            DriverTrafficSplit::new(0, 100, 0, 1),
            DriverTrafficSplit::new(0, 0, 0, 99),
        ] {
            assert!(split.validate().is_err(), "{split:?} must be rejected");
        }
    }

    #[test]
    fn validate_accepts_up_to_four_shares_at_zero() {
        for split in [
            DriverTrafficSplit::new(100, 0, 0, 0),
            DriverTrafficSplit::new(0, 100, 0, 0),
            DriverTrafficSplit::new(0, 0, 100, 0),
            DriverTrafficSplit::new(50, 50, 0, 0),
            DriverTrafficSplit::new(50, 0, 50, 0),
            DriverTrafficSplit::new(0, 50, 50, 0),
            DriverTrafficSplit::new(33, 33, 34, 0),
            DriverTrafficSplit::new(0, 0, 0, 100),
            DriverTrafficSplit::new(25, 25, 25, 25),
            DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100),
            DriverTrafficSplit::with_agy_3p(20, 20, 20, 20, 20),
        ] {
            split.validate().expect("valid split rejected");
        }
    }

    #[test]
    fn all_zero_error_names_the_real_total() {
        let err = DriverTrafficSplit::new(0, 0, 0, 0).validate().unwrap_err();
        assert_eq!(
            err,
            DriverTrafficSplitError::NotOneHundred {
                grok: 0,
                claude: 0,
                codex: 0,
                agy: 0,
                agy_3p: 0,
                kiro: 0,
                bedrock: 0,
                openrouter: 0,
                openrouter_ergo: 0,
                total: 0,
            }
        );
    }

    /// The error reports the true total rather than a wrapped `u8`.
    #[test]
    fn oversized_split_reports_unwrapped_total() {
        let err = DriverTrafficSplit::new(255, 255, 255, 255).validate().unwrap_err();
        assert!(err.to_string().contains("agy=255"));
        let DriverTrafficSplitError::NotOneHundred { total, .. } = err;
        assert_eq!(total, 1020);
    }

    /// Every bucket in `[0, 100)` lands on exactly the share each driver was
    /// given — no rounding, no gap, no overlap.
    #[test]
    fn buckets_partition_exactly_by_share() {
        for split in [
            DriverTrafficSplit::new(0, 100, 0, 0),
            DriverTrafficSplit::new(10, 60, 30, 0),
            DriverTrafficSplit::new(0, 0, 100, 0),
            DriverTrafficSplit::new(100, 0, 0, 0),
            DriverTrafficSplit::new(1, 98, 1, 0),
            DriverTrafficSplit::new(33, 33, 34, 0),
            DriverTrafficSplit::new(0, 0, 0, 100),
            DriverTrafficSplit::new(10, 20, 30, 40),
            DriverTrafficSplit::new(0, 0, 99, 1),
            DriverTrafficSplit::new(0, 0, 1, 99),
            DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100),
            DriverTrafficSplit::with_agy_3p(10, 20, 30, 25, 15),
        ] {
            let mut counts = (0u8, 0u8, 0u8, 0u8, 0u8);
            for bucket in 0..100u8 {
                match split.driver_for_bucket(bucket) {
                    DRIVER_SLUG_GROK => counts.0 += 1,
                    DRIVER_SLUG_CLAUDE => counts.1 += 1,
                    DRIVER_SLUG_CODEX => counts.2 += 1,
                    DRIVER_SLUG_AGY => counts.3 += 1,
                    DRIVER_SLUG_AGY_3P => counts.4 += 1,
                    other => panic!("unexpected driver {other}"),
                }
            }
            assert_eq!(
                counts,
                (split.grok, split.claude, split.codex, split.agy, split.agy_3p),
                "{split:?}"
            );
        }
    }

    /// A driver at 0 must be unreachable across the whole bucket space, not
    /// merely unlikely.
    #[test]
    fn zero_share_is_unreachable() {
        let split = DriverTrafficSplit::new(0, 40, 60, 0);
        for bucket in 0..100u8 {
            assert_ne!(split.driver_for_bucket(bucket), DRIVER_SLUG_GROK);
        }
        let split = DriverTrafficSplit::new(60, 40, 0, 0);
        for bucket in 0..100u8 {
            assert_ne!(split.driver_for_bucket(bucket), DRIVER_SLUG_CODEX);
        }
        let split = DriverTrafficSplit::new(60, 0, 40, 0);
        for bucket in 0..100u8 {
            assert_ne!(split.driver_for_bucket(bucket), DRIVER_SLUG_CLAUDE);
        }
        let split = DriverTrafficSplit::new(20, 40, 40, 0);
        for bucket in 0..100u8 {
            assert_ne!(split.driver_for_bucket(bucket), DRIVER_SLUG_AGY);
            assert_ne!(split.driver_for_bucket(bucket), DRIVER_SLUG_AGY_3P);
        }
        let split = DriverTrafficSplit::with_agy_3p(0, 100, 0, 0, 0);
        for bucket in 0..100u8 {
            assert_ne!(split.driver_for_bucket(bucket), DRIVER_SLUG_AGY_3P);
        }
    }

    /// Appending `agy-3p` at 0% must not move any existing bucket assignment.
    #[test]
    fn appending_a_zero_agy_3p_share_leaves_every_bucket_on_its_previous_driver() {
        for split in [
            DriverTrafficSplit::new(0, 100, 0, 0),
            DriverTrafficSplit::new(10, 60, 30, 0),
            DriverTrafficSplit::new(10, 20, 30, 40),
            DriverTrafficSplit::new(0, 0, 0, 100),
            DriverTrafficSplit::new(33, 33, 34, 0),
        ] {
            assert_eq!(split.agy_3p, 0);
            let four_way_line: Vec<_> = (0..100u8)
                .map(|bucket| {
                    if bucket < split.codex {
                        DRIVER_SLUG_CODEX
                    } else if u16::from(bucket) < u16::from(split.codex) + u16::from(split.claude) {
                        DRIVER_SLUG_CLAUDE
                    } else if u16::from(bucket)
                        < u16::from(split.codex) + u16::from(split.claude) + u16::from(split.grok)
                    {
                        DRIVER_SLUG_GROK
                    } else {
                        DRIVER_SLUG_AGY
                    }
                })
                .collect();
            for bucket in 0..100u8 {
                assert_eq!(
                    split.driver_for_bucket(bucket),
                    four_way_line[usize::from(bucket)],
                    "{split:?} bucket {bucket}"
                );
            }
        }
    }

    /// Raising `grok` at `claude`'s expense must not disturb any row already
    /// allocated to `codex` — the anchoring property the bucket order buys.
    #[test]
    fn moving_the_claude_grok_boundary_leaves_codex_rows_alone() {
        let before = DriverTrafficSplit::new(0, 70, 30, 0);
        let after = DriverTrafficSplit::new(20, 50, 30, 0);
        for bucket in 0..100u8 {
            if before.driver_for_bucket(bucket) == DRIVER_SLUG_CODEX {
                assert_eq!(after.driver_for_bucket(bucket), DRIVER_SLUG_CODEX, "bucket {bucket}");
            }
        }
    }

    /// A split equivalent to the superseded single-Codex-percentage scheme
    /// (`bucket < percentage` → codex) must allocate identically, so rows
    /// decided under it keep their driver.
    #[test]
    fn codex_low_end_matches_the_superseded_percentage_scheme() {
        for percentage in [0u8, 1, 25, 50, 99, 100] {
            let split = DriverTrafficSplit::new(0, 100 - percentage, percentage, 0);
            for bucket in 0..100u8 {
                let expected_codex = bucket < percentage;
                assert_eq!(
                    split.driver_for_bucket(bucket) == DRIVER_SLUG_CODEX,
                    expected_codex,
                    "percentage {percentage}, bucket {bucket}"
                );
            }
        }
    }

    /// With every driver eligible, restricting changes nothing: the
    /// renormalised line is the configured line, bucket for bucket. Proves
    /// `driver_for_bucket_among` is a strict generalisation rather than a
    /// second, subtly different allocator.
    #[test]
    fn full_eligibility_reproduces_the_unrestricted_line_exactly() {
        let all = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER;
        for split in [
            DriverTrafficSplit::new(0, 100, 0, 0),
            DriverTrafficSplit::new(10, 60, 30, 0),
            DriverTrafficSplit::new(33, 33, 34, 0),
            DriverTrafficSplit::new(1, 98, 1, 0),
            DriverTrafficSplit::new(0, 0, 100, 0),
            DriverTrafficSplit::new(10, 20, 30, 40),
            DriverTrafficSplit::new(0, 0, 0, 100),
            DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100),
            DriverTrafficSplit::with_agy_3p(10, 20, 30, 25, 15),
        ] {
            for bucket in 0..100u8 {
                assert_eq!(
                    split.driver_for_bucket_among(bucket, &all).unwrap(),
                    split.driver_for_bucket(bucket),
                    "{split:?} bucket {bucket}",
                );
            }
            assert_eq!(
                shares_over(&split, &all).unwrap(),
                vec![
                    (DRIVER_SLUG_CODEX, split.codex),
                    (DRIVER_SLUG_CLAUDE, split.claude),
                    (DRIVER_SLUG_GROK, split.grok),
                    (DRIVER_SLUG_AGY, split.agy),
                    (DRIVER_SLUG_AGY_3P, split.agy_3p),
                    (DRIVER_SLUG_KIRO, split.kiro),
                    (DRIVER_SLUG_BEDROCK, split.bedrock),
                    (DRIVER_SLUG_OPENROUTER, split.openrouter),
                    (DRIVER_SLUG_OPENROUTER_ERGO, split.openrouter_ergo),
                ],
            );
        }
    }

    /// The operator's proportions survive the restriction: dropping a driver
    /// redistributes its share between the survivors *in proportion to what
    /// they already had*, not evenly.
    #[test]
    fn renormalising_preserves_the_configured_proportions() {
        let split = DriverTrafficSplit::new(30, 50, 20, 0);
        // {codex, claude} keep 20:50 → 28.57 : 71.43 → 28/72 by cumulative
        // flooring (codex's boundary floors to 28, claude takes the rest).
        assert_eq!(
            shares_over(&split, &[DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX]).unwrap(),
            vec![(DRIVER_SLUG_CODEX, 28), (DRIVER_SLUG_CLAUDE, 72)],
        );
        // claude:grok of 50:30 renormalises to 62/38 (floor(50 * 100 / 80) = 62).
        assert_eq!(
            shares_over(&split, &[DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK]).unwrap(),
            vec![(DRIVER_SLUG_CLAUDE, 62), (DRIVER_SLUG_GROK, 38)],
        );
        // A single eligible driver takes everything it is allowed to take.
        assert_eq!(
            shares_over(&split, &[DRIVER_SLUG_GROK]).unwrap(),
            vec![(DRIVER_SLUG_GROK, 100)],
        );
    }

    /// The renormalised line is still an exact partition of `[0, 100)`: the
    /// per-driver bucket counts equal the renormalised shares, which sum to
    /// 100. No gap, no overlap, no bucket unaccounted for.
    #[test]
    fn renormalised_buckets_partition_exactly() {
        let subsets: [&[&str]; 6] = [
            &[DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE],
            &[DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK],
            &[DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK],
            &[DRIVER_SLUG_CODEX],
            &[DRIVER_SLUG_CLAUDE],
            &[DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK],
        ];
        for split in [
            DriverTrafficSplit::new(33, 33, 34, 0),
            DriverTrafficSplit::new(10, 60, 30, 0),
            DriverTrafficSplit::new(1, 98, 1, 0),
            DriverTrafficSplit::new(0, 50, 50, 0),
        ] {
            for eligible in subsets {
                let Ok(shares) = shares_over(&split, eligible) else {
                    continue; // covered by the every-eligible-driver-at-zero test
                };
                assert_eq!(
                    shares.iter().map(|(_, s)| u16::from(*s)).sum::<u16>(),
                    100,
                    "{split:?} over {eligible:?}",
                );
                for (driver, share) in shares {
                    let count = (0..100u8)
                        .filter(|b| split.driver_for_bucket_among(*b, eligible).unwrap() == driver)
                        .count();
                    assert_eq!(
                        count,
                        usize::from(share),
                        "{split:?} over {eligible:?}, driver {driver}"
                    );
                }
            }
        }
    }

    /// The hard invariant: a driver outside the eligible set is never
    /// returned, for any split and any bucket.
    #[test]
    fn an_ineligible_driver_is_never_allocated() {
        let subsets: [&[&str]; 3] = [
            &[DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE],
            &[DRIVER_SLUG_CLAUDE],
            &[DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK],
        ];
        for split in [
            DriverTrafficSplit::new(0, 100, 0, 0),
            DriverTrafficSplit::new(80, 10, 10, 0),
            DriverTrafficSplit::new(33, 33, 34, 0),
            DriverTrafficSplit::new(100, 0, 0, 0),
        ] {
            for eligible in subsets {
                for bucket in 0..100u8 {
                    match split.driver_for_bucket_among(bucket, eligible) {
                        Ok(driver) => assert!(
                            eligible.contains(&driver),
                            "{split:?} allocated ineligible {driver} (eligible {eligible:?}) at bucket {bucket}",
                        ),
                        // Only ever the all-eligible-at-zero case; never a
                        // silent fallback to an ineligible driver.
                        Err(err) => assert!(
                            matches!(err, EligibleAllocationError::EveryEligibleDriverAtZero { .. }),
                            "unexpected {err:?}",
                        ),
                    }
                }
            }
        }
    }

    /// Zero survives renormalisation: an eligible driver at 0 stays at 0
    /// rather than being handed a slice of the ineligible driver's share.
    #[test]
    fn a_zero_share_stays_zero_after_renormalising() {
        let split = DriverTrafficSplit::new(0, 40, 60, 0);
        let eligible = [DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK];
        assert_eq!(
            shares_over(&split, &eligible).unwrap(),
            vec![(DRIVER_SLUG_CODEX, 100), (DRIVER_SLUG_GROK, 0)],
        );
        for bucket in 0..100u8 {
            assert_eq!(
                split.driver_for_bucket_among(bucket, &eligible).unwrap(),
                DRIVER_SLUG_CODEX
            );
        }
    }

    /// An empty eligible set — or one naming only drivers this split does
    /// not cover — is an error, never a fallback.
    #[test]
    fn an_empty_eligible_set_is_an_error() {
        let split = DriverTrafficSplit::new(10, 60, 30, 0);
        assert_eq!(
            shares_over(&split, &[]).unwrap_err(),
            EligibleAllocationError::NoEligibleDriver,
        );
        assert_eq!(
            split.driver_for_bucket_among(0, &["copilot"]).unwrap_err(),
            EligibleAllocationError::NoEligibleDriver,
        );
    }

    /// Every eligible driver at 0 is an error too: the operator said "send
    /// nothing there", and allocation honours that rather than overruling it
    /// with a default. The message names both the eligible set and the split
    /// so the operator can see which of the two to change.
    #[test]
    fn every_eligible_driver_at_zero_is_an_error_naming_both_sides() {
        let split = DriverTrafficSplit::new(0, 100, 0, 0);
        let err = split
            .driver_for_bucket_among(7, &[DRIVER_SLUG_GROK, DRIVER_SLUG_CODEX])
            .unwrap_err();
        assert_eq!(
            err,
            EligibleAllocationError::EveryEligibleDriverAtZero {
                eligible: vec![DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK],
                split,
            },
        );
        let text = err.to_string();
        assert!(text.contains("codex, grok"), "{text}");
        assert!(text.contains("claude=100"), "{text}");
    }

    /// The eligible set is a set: order and duplicates do not change the
    /// answer, so two call sites that compute it differently cannot disagree.
    #[test]
    fn eligible_set_order_and_duplicates_do_not_matter() {
        let split = DriverTrafficSplit::new(20, 50, 30, 0);
        let canonical: Vec<_> = (0..100u8)
            .map(|b| {
                split
                    .driver_for_bucket_among(b, &[DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK])
                    .unwrap()
            })
            .collect();
        for eligible in [
            vec![DRIVER_SLUG_GROK, DRIVER_SLUG_CODEX],
            vec![DRIVER_SLUG_GROK, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK],
        ] {
            let got: Vec<_> = (0..100u8)
                .map(|b| split.driver_for_bucket_among(b, &eligible).unwrap())
                .collect();
            assert_eq!(got, canonical, "{eligible:?}");
        }
    }

    #[test]
    fn share_for_covers_every_bucket_driver() {
        let split = DriverTrafficSplit {
            grok: 10,
            claude: 40,
            codex: 20,
            agy: 15,
            agy_3p: 5,
            kiro: 6,
            bedrock: 3,
            openrouter: 1,
            openrouter_ergo: 0,
        };
        let serialized = serde_json::to_value(split).unwrap();
        let fields = serialized.as_object().unwrap();
        assert_eq!(fields.len(), DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.len());
        for slug in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            let expected = fields
                .get(slug)
                .and_then(|v| v.as_u64())
                .and_then(|v| u8::try_from(v).ok())
                .unwrap_or_else(|| panic!("serialized split missing u8 share for {slug}: {serialized}"));
            assert_eq!(split.share_for(slug), Some(expected), "{slug}");
        }
        assert_eq!(split.share_for("copilot"), None);
    }

    #[test]
    fn json_round_trips_and_defaults_a_missing_agy_3p_share() {
        let split = DriverTrafficSplit::with_agy_3p(10, 20, 30, 35, 5);
        let json = serde_json::to_string(&split).unwrap();
        assert!(json.contains("\"agy-3p\":5"), "{json}");
        assert_eq!(serde_json::from_str::<DriverTrafficSplit>(&json).unwrap(), split);
        // The original four shares remain required on the wire. `agy-3p` is
        // filled with 0 when absent so a stored four-share setting decodes.
        for driver in [DRIVER_SLUG_CODEX, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK, DRIVER_SLUG_AGY] {
            let mut value = serde_json::to_value(split).unwrap();
            value.as_object_mut().unwrap().remove(driver);
            assert!(serde_json::from_value::<DriverTrafficSplit>(value).is_err(), "{driver}");
        }
        let four_share: DriverTrafficSplit =
            serde_json::from_str(r#"{"grok":10,"claude":20,"codex":30,"agy":40}"#).unwrap();
        assert_eq!(four_share, DriverTrafficSplit::new(10, 20, 30, 40));
        assert_eq!(four_share.agy_3p, 0);
    }

    #[test]
    fn eight_way_renormalisation_covers_every_eligible_subset() {
        let drivers = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER;
        for split in [
            DriverTrafficSplit {
                bedrock: 10,
                kiro: 10,
                ..DriverTrafficSplit::with_agy_3p(10, 10, 30, 15, 15)
            },
            DriverTrafficSplit {
                bedrock: 100,
                ..DriverTrafficSplit::new(0, 0, 0, 0)
            },
            DriverTrafficSplit {
                kiro: 10,
                ..DriverTrafficSplit::with_agy_3p(10, 20, 30, 15, 15)
            },
            DriverTrafficSplit {
                kiro: 100,
                ..DriverTrafficSplit::new(0, 0, 0, 0)
            },
            DriverTrafficSplit {
                openrouter: 5,
                ..DriverTrafficSplit::new(0, 95, 0, 0)
            },
            DriverTrafficSplit {
                bedrock: 10,
                openrouter_ergo: 10,
                ..DriverTrafficSplit::new(0, 80, 0, 0)
            },
            DriverTrafficSplit::new(10, 20, 30, 40),
            DriverTrafficSplit::new(0, 33, 34, 33),
            DriverTrafficSplit::default(),
            DriverTrafficSplit::new(0, 0, 0, 100),
            DriverTrafficSplit::with_agy_3p(10, 20, 30, 25, 15),
            DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100),
        ] {
            for mask in 1..(1 << drivers.len()) {
                let eligible: Vec<_> = drivers
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| mask & (1 << i) != 0)
                    .map(|(_, driver)| *driver)
                    .collect();
                let total: u16 = eligible
                    .iter()
                    .map(|driver| u16::from(split.share_for(driver).unwrap()))
                    .sum();
                let mut counts = [0u16; DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.len()];
                for bucket in 0..100 {
                    let result = split.driver_for_bucket_among(bucket, &eligible);
                    if total == 0 {
                        assert!(matches!(
                            result,
                            Err(EligibleAllocationError::EveryEligibleDriverAtZero { .. })
                        ));
                    } else {
                        let driver = result.unwrap();
                        assert!(eligible.contains(&driver));
                        counts[drivers.iter().position(|d| *d == driver).unwrap()] += 1;
                    }
                }
                if total == 0 {
                    continue;
                }
                assert_eq!(counts.iter().sum::<u16>(), 100);
                for (i, driver) in drivers.iter().enumerate() {
                    let share = if eligible.contains(driver) {
                        u16::from(split.share_for(driver).unwrap())
                    } else {
                        0
                    };
                    let exact = share * 100;
                    assert!(
                        counts[i] == exact / total || counts[i] == exact.div_ceil(total),
                        "{split:?} {eligible:?} {driver}"
                    );
                    if share == 0 {
                        assert_eq!(counts[i], 0);
                    }
                }
            }
        }
        let split = DriverTrafficSplit::new(10, 20, 30, 40);
        assert_eq!(
            shares_over(&split, &[DRIVER_SLUG_CODEX, DRIVER_SLUG_AGY]).unwrap(),
            vec![(DRIVER_SLUG_CODEX, 42), (DRIVER_SLUG_AGY, 58)]
        );
    }

    #[test]
    fn bedrock_concurrency_limit_decodes_old_payloads_and_round_trips_progress() {
        let mut cap: BedrockConcurrencyLimit = serde_json::from_value(serde_json::json!({
            "limit": 1, "max_limit": 3, "occupancy": 1, "adaptive_enabled": true
        }))
        .unwrap();
        assert!(cap.progress_line.is_none());
        assert!(cap.probe_active_secs.is_none());
        cap.progress_line = Some("Next increase, to 2: 1 more request.".into());
        let decoded: BedrockConcurrencyLimit = serde_json::from_value(serde_json::to_value(&cap).unwrap()).unwrap();
        assert_eq!(decoded, cap);
    }
}
