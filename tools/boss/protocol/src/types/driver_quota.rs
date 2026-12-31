//! Per-driver provider quota usage: what each coding-agent CLI's own
//! provider says is left of the maintainer's subscription window.
//!
//! # What this is, and what it deliberately is not
//!
//! Every figure here originates from the *provider*, obtained through the
//! driver's own CLI or the endpoint that CLI reads. Boss's internal token
//! accounting (`cost_report`, the per-execution spend rows) is a different
//! number measuring a different thing, and the two must never be presented
//! as interchangeable — Boss sees only the work Boss dispatched, the
//! provider sees the whole subscription. Nothing in this module is derived
//! from Boss-side accounting.
//!
//! # Why failure is modelled, not swallowed
//!
//! A quota display that renders a broken fetch as blank, as zero, or as a
//! dash reads exactly like "plenty of headroom" at the moment the maintainer
//! most needs the truth. So there is no `Option<f64>` here: an entry is
//! either a [`DriverQuotaOutcome::Reading`] carrying a real provider figure,
//! or a [`DriverQuotaOutcome::Unavailable`] carrying a typed
//! [`DriverQuotaFailureKind`] and a short human reason. A healthy 0% and a
//! failed probe are different variants, so no renderer can confuse them
//! even by accident.
//!
//! Staleness is modelled the same way: every entry carries its own
//! `observed_at_epoch_s`, so "3% used" is never shown without the "as of"
//! that makes it meaningful.

use serde::{Deserialize, Serialize};

/// The window a [`DriverQuotaReading`] describes. Each provider expresses
/// its own limit period differently; this normalises the common case
/// (a rolling week — what the drivers currently report) while keeping
/// anything else expressible rather than silently relabelled as weekly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DriverQuotaWindow {
    /// A rolling seven-day window.
    Weekly,
    /// Any other window the provider reported, in whole minutes. Kept
    /// distinct so a provider that changes its window length surfaces as
    /// "over 43200 minutes" rather than being mislabelled "this week".
    Other { minutes: u32 },
}

impl DriverQuotaWindow {
    /// Classify a provider-reported window length. Exactly one week becomes
    /// [`Self::Weekly`]; anything else stays [`Self::Other`] verbatim.
    pub fn from_minutes(minutes: u32) -> Self {
        if minutes == MINUTES_PER_WEEK {
            Self::Weekly
        } else {
            Self::Other { minutes }
        }
    }
}

/// Minutes in a seven-day window — the value Codex reports as
/// `windowDurationMins` for its weekly limit.
pub const MINUTES_PER_WEEK: u32 = 7 * 24 * 60;

/// One driver's successfully-read provider figure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverQuotaReading {
    /// Percentage of the window consumed, as the provider reported it.
    /// Not rounded, not clamped, not derived from anything else.
    pub used_percent: f64,
    /// The window `used_percent` is a fraction of.
    pub window: DriverQuotaWindow,
    /// Epoch seconds at which the window resets, when the provider gives a
    /// machine-readable instant. `None` is normal — see `resets_at_text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_epoch_s: Option<i64>,
    /// The provider's own human-readable reset phrasing, kept verbatim when
    /// that is all it offers (Claude's `/usage` prints "Aug 25 at 7pm
    /// (America/Chicago)" and no timestamp). Rendered as-is rather than
    /// parsed into an instant Boss would then have to guess the year for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_text: Option<String>,
    /// Short provenance string naming the mechanism that produced this
    /// figure (e.g. `claude -p /usage`). Shown in the UI so the maintainer
    /// can tell at a glance which mechanism
    /// answered, and never has to wonder whether a number is Boss's own
    /// accounting wearing a provider label.
    pub source: String,
    /// Every reported window. The scalar fields above remain the legacy
    /// summary for older clients; new clients render this list instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub windows: Vec<DriverQuotaLimit>,
    /// A provider report that cannot establish dispatch eligibility, for example
    /// plan credits with separately expiring bonus pools. Render this explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_only_reason: Option<String>,
    /// Optional provider credit observation, independent of quota windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<DriverCreditState>,
}

/// Credits and the explicit spending preference are independent observations.
/// Unknown fields never authorize credit spending or imply a positive balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverCreditState {
    /// Claude reports monetary spending headroom, not whole AI credits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ClaudeUsageCredits>,
    /// ChatGPT credits as Codex reports them. Codex has no owner preference
    /// to read, so `enabled` stays `None` for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<CodexCredits>,
    /// Explicit owner preference; absent or invalid settings remain unknown.
    pub enabled: Option<bool>,
    /// Whole AI credits reported by the provider; zero is a valid observation.
    pub remaining_credits: Option<u64>,
}

impl DriverCreditState {
    pub fn available(self) -> bool {
        self.enabled == Some(true) && self.remaining_credits.is_some_and(|balance| balance > 0)
    }
}

/// Codex's credit observation, taken from the plan snapshot of the same
/// rate-limit reply that backs the CLI's `/status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexCredits {
    /// The account has no finite credit balance.
    pub unlimited: bool,
    /// The provider reports a usable balance and no credit or spend cap is hit.
    pub payable: bool,
}

/// Claude's extra-usage observation. Missing fields never establish capacity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeUsageCredits {
    /// Remaining monthly spending headroom in US cents, rounded down.
    pub remaining_usd_cents: Option<u64>,
    /// The provider explicitly confirms credits can pay and no spend cap is hit.
    pub payable: Option<bool>,
}

impl DriverCreditState {
    pub fn claude_available(self) -> bool {
        self.enabled == Some(true)
            && self
                .claude
                .is_some_and(|c| c.payable == Some(true) && c.remaining_usd_cents.is_some_and(|n| n > 0))
    }

    pub fn codex_available(self) -> bool {
        self.codex.is_some_and(|c| c.payable)
    }

    pub fn codex_evidence(self) -> String {
        let balance = match (self.codex, self.remaining_credits) {
            (Some(c), _) if c.unlimited => "unlimited".to_owned(),
            (_, Some(n)) => format!("{n} remaining"),
            _ => "balance unknown".to_owned(),
        };
        let payable = match self.codex {
            Some(c) if c.payable => "provider reports credits can pay",
            _ => "credits unavailable or exhausted",
        };
        format!("ChatGPT credits: {balance}; {payable}")
    }

    pub fn claude_evidence(self) -> String {
        let state = match self.enabled {
            Some(true) => "enabled",
            Some(false) => "disabled",
            None => "unknown",
        };
        let headroom = self
            .claude
            .and_then(|c| c.remaining_usd_cents)
            .map(|n| format!("${}.{:02} USD monthly headroom remaining", n / 100, n % 100))
            .unwrap_or_else(|| "remaining monthly headroom unknown".into());
        let payable = match self.claude.and_then(|c| c.payable) {
            Some(true) => "provider confirms credits can pay",
            Some(false) => "credits unavailable or exhausted",
            None => "credit availability unreadable",
        };
        format!("Usage credits {state}; {headroom}; {payable}")
    }
}

/// One independent allowance, retaining the provider's window and group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverQuotaLimit {
    pub id: String,
    pub label: String,
    pub model_group: Option<String>,
    /// Compatibility headline selected by the parser, independent of model scope.
    #[serde(default)]
    #[builder(default)]
    pub is_summary: bool,
    /// Provider-derived mark that this allowance covers all models for the driver.
    #[serde(default)]
    #[builder(default)]
    pub covers_all_models: bool,
    /// False for a group that Boss does not dispatch through this driver.
    pub applies_to_dispatch: bool,
    pub used_percent: f64,
    pub window: DriverQuotaWindow,
    pub resets_at_epoch_s: Option<i64>,
    pub resets_at_text: Option<String>,
    pub source: String,
    /// The provider's own absolute figures behind `used_percent`, in the
    /// provider's unit, when it reports them (Kiro: plan credits). `None`
    /// for a provider that reports a percentage only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_amount: Option<f64>,
}

impl DriverQuotaLimit {
    pub fn exhausted_at(&self, now: i64) -> bool {
        self.used_percent.is_finite()
            && self.used_percent >= 100.0
            && self.resets_at_epoch_s.is_none_or(|reset| reset > now)
    }

    pub fn reset_marks(&self) -> QuotaResetMarks<'_> {
        QuotaResetMarks {
            resets_at_epoch_s: self.resets_at_epoch_s,
            resets_at_text: self.resets_at_text.as_deref(),
            used_percent: self.used_percent,
        }
    }
}

/// The figures of one stored reading of an allowance that show whether it reset.
#[derive(Debug, Clone, Copy)]
pub struct QuotaResetMarks<'a> {
    pub resets_at_epoch_s: Option<i64>,
    pub resets_at_text: Option<&'a str>,
    pub used_percent: f64,
}

impl QuotaResetMarks<'_> {
    /// Whether the interval from this reading to `end` spans a reset: this
    /// reading's reset instant is no later than `end_observed_at`, the reported
    /// instant or text changed, or, with no instant on either side, usage fell.
    /// An epoch of zero or less is no reset instant.
    pub fn crossed_reset(self, end: Self, end_observed_at: i64) -> bool {
        let start_reset = self.resets_at_epoch_s.filter(|epoch| *epoch > 0);
        let end_reset = end.resets_at_epoch_s.filter(|epoch| *epoch > 0);
        if start_reset.is_some_and(|reset| reset <= end_observed_at) {
            return true;
        }
        if let (Some(left), Some(right)) = (start_reset, end_reset)
            && left != right
        {
            return true;
        }
        if let (Some(left), Some(right)) = (self.resets_at_text, end.resets_at_text)
            && left != right
        {
            return true;
        }
        start_reset.is_none() && end_reset.is_none() && end.used_percent < self.used_percent
    }
}

impl DriverQuotaReading {
    /// Retain a provider window as the compatibility summary, never an average.
    pub fn from_windows(mut windows: Vec<DriverQuotaLimit>, summary: usize) -> Self {
        // The parser's selected summary is the provider-derived mark of the
        // allowance that covers every model. Keep it on the window itself so
        // it survives persistence and reaches the stored calibration.
        for (index, window) in windows.iter_mut().enumerate() {
            window.is_summary = index == summary;
        }
        let first = &windows[summary];
        Self {
            used_percent: first.used_percent,
            window: first.window,
            resets_at_epoch_s: first.resets_at_epoch_s,
            resets_at_text: first.resets_at_text.clone(),
            source: first.source.clone(),
            windows,
            display_only_reason: None,
            credits: None,
        }
    }
}

/// Why a driver's quota could not be read. Distinct variants because the
/// remedies differ: a missing CLI is an install, an expired token is a
/// login, an unparseable output is a Boss-side parser fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverQuotaFailureKind {
    /// The driver's CLI is not installed or not on `PATH`.
    NotInstalled,
    /// The provider returned no quota for the driver's model group.
    NotReported,
    /// The CLI ran (or the endpoint answered) but the operator is not
    /// logged in, or the stored credential has expired.
    NotAuthenticated,
    /// The probe ran and failed: non-zero exit, transport error, provider
    /// error response.
    ProbeFailed,
    /// The probe produced output Boss could not turn into a figure. A
    /// distinct kind because it means the provider changed its format and
    /// the parser needs updating — not that the maintainer did anything.
    Unparseable,
    /// The probe exceeded its per-driver deadline.
    Timeout,
}

impl DriverQuotaFailureKind {
    /// Stable lowercase slug, for logs and the app's wire decoding.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::NotReported => "not_reported",
            Self::NotAuthenticated => "not_authenticated",
            Self::ProbeFailed => "probe_failed",
            Self::Unparseable => "unparseable",
            Self::Timeout => "timeout",
        }
    }

    /// Inverse of [`Self::as_str`]. `None` when the slug is unknown.
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "not_installed" => Some(Self::NotInstalled),
            "not_reported" => Some(Self::NotReported),
            "not_authenticated" => Some(Self::NotAuthenticated),
            "probe_failed" => Some(Self::ProbeFailed),
            "unparseable" => Some(Self::Unparseable),
            "timeout" => Some(Self::Timeout),
            _ => None,
        }
    }
}

/// The result of one probe attempt: a real figure, or a typed failure.
/// There is deliberately no third "unknown" state — see the module doc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DriverQuotaOutcome {
    Reading(DriverQuotaReading),
    Unavailable {
        kind: DriverQuotaFailureKind,
        /// One short sentence the UI shows verbatim. Must never contain a
        /// credential, token, or session identifier — probe implementations
        /// are responsible for keeping provider error bodies out of here.
        reason: String,
    },
}

/// One driver's entry in a [`DriverQuotaSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverQuotaEntry {
    /// Driver slug — one of [`crate::DRIVER_SLUG_CLAUDE`],
    /// [`crate::DRIVER_SLUG_CODEX`], [`crate::DRIVER_SLUG_GROK`], [`crate::DRIVER_SLUG_AGY`],
    /// [`crate::DRIVER_SLUG_AGY_3P`], [`crate::DRIVER_SLUG_KIRO`].
    /// [`crate::DRIVER_SLUG_BEDROCK`] has no quota probe and is absent here.
    pub driver: String,
    /// Epoch seconds when this outcome was produced. Present on failures
    /// too: "we tried at 14:03 and it failed" is information.
    pub observed_at_epoch_s: i64,
    pub outcome: DriverQuotaOutcome,
}

/// Why dispatch is holding or running a driver, matching the projection
/// allocation uses. The Settings quota card renders this instead of
/// inferring a pause from credits, freshness, or quota windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverDispatchState {
    /// Eligible; no quota, credit, credential, or pacing hold.
    Available,
    /// Subscription window is exhausted and confirmed payable credits cover it.
    RunningOnCredits,
    /// A positive credit balance is too old for dispatch to rely on, so the
    /// quota hold still applies. Distinct from [`Self::QuotaHeld`]: the card
    /// must not phrase this as paused until the subscription reset.
    WaitingForFreshCredits,
    /// Subscription or quota window is exhausted and credits do not cover it.
    QuotaHeld,
    /// A provider refusal arrived while credits were covering the plan.
    ProviderRefusal,
    /// Billing, payment, or spending-limit refusal. Credits cannot cover it.
    BillingLimit,
    /// Missing or failed host credentials / sign-in.
    Credentials,
    /// CLI admission refused this driver (binary, version, or other non-auth hold).
    CliAdmission,
    /// Automatic short-window pacing has cap 0 (time-held until resume).
    PacingHeld,
    /// A non-zero concurrency cap is in effect, including a manual override.
    Paced,
}

impl DriverDispatchState {
    /// Dispatch will not start new work on this driver.
    pub fn holds_dispatch(self) -> bool {
        !matches!(self, Self::Available | Self::RunningOnCredits | Self::Paced)
    }
}

/// Per-driver dispatch hold as allocation sees it. `until_epoch_s` is the
/// resume instant when the engine has one; the app formats local time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverDispatchStatus {
    pub driver: String,
    pub explanation: String,
    pub state: DriverDispatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_s: Option<i64>,
}

/// Everything the Preferences pane renders: one entry per implemented
/// driver, plus when the last probe cycle ran.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverQuotaSnapshot {
    /// Scheduling result for an explicit refresh, including partially accepted requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_result: Option<DriverQuotaRefreshResult>,
    /// One entry per driver, in [`DRIVER_QUOTA_ORDER`]. Empty only before
    /// the first probe cycle has ever run, which is exactly the state
    /// `generated_at_epoch_s: None` marks.
    #[serde(default)]
    pub entries: Vec<DriverQuotaEntry>,
    /// Epoch seconds when the most recent probe cycle finished. `None`
    /// means no cycle has run yet in this engine process — the UI shows
    /// "not checked yet", never a zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at_epoch_s: Option<i64>,
    /// `true` when an explicit refresh was declined because one ran too
    /// recently, so the UI can say "showing the cached figures" instead of
    /// leaving the maintainer to wonder why the timestamp did not move.
    #[serde(default)]
    pub refresh_throttled: bool,
    /// Drivers whose probe is still running for the request this snapshot
    /// answers. Non-empty on the immediate reply to an accepted refresh and
    /// on each partial snapshot pushed as individual probes land; empty once
    /// the cycle is complete, on a cached read, and on a declined refresh.
    /// The UI keys each row's in-flight indicator off membership here and
    /// treats an empty list as "nothing left to wait for".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_drivers: Vec<String>,
    /// Engine-computed concurrency pacing status per driver, separate from the
    /// raw provider figures in [`Self::entries`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub pacing: Vec<DriverPacingStatus>,
    /// Engine dispatch hold per driver, the same projection allocation uses.
    /// Empty on older engines; the card then shows probe headlines only and
    /// does not infer a pause from credits or quota windows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub dispatch: Vec<DriverDispatchStatus>,
    /// Retained probe outcomes and engine-computed token totals for the
    /// window named on the request. Absent when the caller did not ask
    /// for history (`since_epoch_s` unset) and on partial progress
    /// pushes while a cycle is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<DriverQuotaHistory>,
}

/// Manual policy overriding automatic short-window concurrency pacing for one driver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DriverPacingOverride {
    /// Derive concurrency cap automatically from the short-window budget and observed rate.
    #[default]
    Auto,
    /// Disable short-window concurrency pacing for this driver (uncapped by pacing).
    Disabled,
    /// Explicit concurrent-worker cap (`>= 1`), raising or replacing the automatic cap.
    Cap { max_workers: usize },
}

/// How a driver or model group's short-window consumption rate was obtained.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverPacingRateSource {
    /// No short-window quota reading applies to this driver yet.
    #[default]
    NoShortWindow,
    /// Cold-start prior used until an in-window consumption interval is observed.
    Prior,
    /// Calibrated from observed provider short-window deltas and recorded worker-hours/tokens.
    Measured,
}

/// Pacing status for one dispatchable short-window limit (and its model group, when present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverModelGroupPacing {
    pub id: String,
    pub label: String,
    #[serde(default)]
    #[builder(default)]
    pub active_workers: usize,
    pub burn_bps_per_worker_hour: u32,
    pub cap: usize,
    #[serde(default)]
    #[builder(default)]
    pub rate_source: DriverPacingRateSource,
    pub reason: String,
    pub remaining_bps: u32,
    pub remaining_secs: i64,
    pub window_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at_epoch_s: Option<i64>,
}

/// Per-driver concurrency pacing summary surfaced in Settings, `DriverEffectiveRouting`, and `bossctl`.
///
/// Kept separate from [`DriverQuotaReading`] so provider-reported percentages are never
/// conflated with Boss's dispatch concurrency pacing or run-history rate measurements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverPacingStatus {
    pub driver: String,
    #[serde(default)]
    #[builder(default)]
    pub active_workers: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub groups: Vec<DriverModelGroupPacing>,
    #[serde(default)]
    #[builder(default)]
    pub measured_runs: usize,
    #[serde(default)]
    #[builder(default)]
    pub override_mode: DriverPacingOverride,
    #[serde(default)]
    #[builder(default)]
    pub rate_source: DriverPacingRateSource,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burn_bps_per_worker_hour: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_bps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_worker_hour_tenths: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_worker_hour: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u32>,
}

/// Per-driver result of an explicit refresh request, decided by the engine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DriverQuotaRefreshResult {
    pub refreshed: Vec<String>,
    pub checked_recently: Vec<String>,
    pub retry_backoff: Vec<String>,
}

/// Retained quota readings plus the per-interval token totals computed
/// from Boss's own cost records for the same windows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DriverQuotaHistory {
    /// Consecutive-reading intervals, one per driver and quota window.
    /// Failures are not interval endpoints; they stay in [`Self::samples`].
    #[serde(default)]
    pub intervals: Vec<DriverQuotaHistoryInterval>,
    /// Every stored probe outcome in the requested window, including
    /// failures, oldest first.
    #[serde(default)]
    pub samples: Vec<DriverQuotaEntry>,
}

/// One allowance's observed changes in a usage-report bucket. No interpolation
/// across missing probes or resets is permitted. Whole snapshot pairs are
/// assigned to the bucket containing their endpoint, never prorated. Day
/// buckets follow the report's `time_zone`; other widths are UTC-aligned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverQuotaUsageBucket {
    pub driver: String,
    pub limit_id: Option<String>,
    pub limit_label: Option<String>,
    pub window: DriverQuotaWindow,
    pub start_epoch_s: i64,
    /// Sum of observed percentage-point changes, not percent growth.
    pub used_percent_change: Option<f64>,
    pub crossed_reset: bool,
    pub has_gap: bool,
    /// Duration covered by the accepted snapshot pairs, not the bucket width.
    pub observed_seconds: i64,
    /// Driver-wide tokens for those same pairs; never model-group attribution.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
}

/// One pair of consecutive successful readings for the same driver and
/// quota window, with Boss-side token totals for `[start, end)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverQuotaHistoryInterval {
    /// Driver slug — same vocabulary as [`DriverQuotaEntry::driver`].
    pub driver: String,
    /// Provider allowance id from [`DriverQuotaLimit::id`], when the
    /// underlying readings carried per-window limits. `None` for legacy
    /// summary-only snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    /// Human-readable allowance label from [`DriverQuotaLimit::label`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_label: Option<String>,
    /// Optional model group from [`DriverQuotaLimit::model_group`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    /// Provider-derived all-models mark carried from the stored allowance.
    #[serde(default)]
    #[builder(default)]
    pub covers_all_models: bool,
    /// The provider window reset between the two readings; no delta is meaningful.
    #[serde(default)]
    #[builder(default)]
    pub crossed_reset: bool,
    /// One boundary predates token capture; totals are not a complete measurement.
    #[serde(default)]
    #[builder(default)]
    pub tokens_unknown: bool,
    /// Token totals by model for `[start_epoch_s, end_epoch_s)`.
    #[builder(default)]
    pub by_model: Vec<super::CostBucket>,
    pub end_epoch_s: i64,
    pub end_used_percent: f64,
    pub start_epoch_s: i64,
    pub start_used_percent: f64,
    pub tokens: super::CostMeasurement,
    pub window: DriverQuotaWindow,
}

/// Display order for the six quota entries. Alphabetical so the pane
/// reads the same way every time regardless of which probe finished first.
/// `agy-3p` is produced by fanning out the single Antigravity `/usage` read.
pub const DRIVER_QUOTA_ORDER: [&str; 6] = [
    super::DRIVER_SLUG_AGY,
    super::DRIVER_SLUG_AGY_3P,
    super::DRIVER_SLUG_CLAUDE,
    super::DRIVER_SLUG_CODEX,
    super::DRIVER_SLUG_GROK,
    super::DRIVER_SLUG_KIRO,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_window_recognised_from_minutes() {
        assert_eq!(DriverQuotaWindow::from_minutes(10080), DriverQuotaWindow::Weekly);
    }

    #[test]
    fn non_weekly_window_kept_verbatim_rather_than_relabelled() {
        assert_eq!(
            DriverQuotaWindow::from_minutes(300),
            DriverQuotaWindow::Other { minutes: 300 }
        );
    }

    #[test]
    fn old_single_reading_payload_remains_readable() {
        let old = r#"{"state":"reading","used_percent":26.3,"window":{"kind":"weekly"},"source":"probe"}"#;
        let outcome: DriverQuotaOutcome = serde_json::from_str(old).unwrap();
        let DriverQuotaOutcome::Reading(reading) = outcome else {
            panic!("reading")
        };
        assert_eq!(reading.used_percent, 26.3);
        assert!(reading.windows.is_empty());
    }

    #[test]
    fn healthy_zero_and_failure_are_different_wire_shapes() {
        let healthy = serde_json::to_value(DriverQuotaOutcome::Reading(DriverQuotaReading {
            windows: Vec::new(),
            display_only_reason: None,
            credits: None,
            used_percent: 0.0,
            window: DriverQuotaWindow::Weekly,
            resets_at_epoch_s: None,
            resets_at_text: None,
            source: "probe".to_owned(),
        }))
        .expect("serialize");
        let failed = serde_json::to_value(DriverQuotaOutcome::Unavailable {
            kind: DriverQuotaFailureKind::NotAuthenticated,
            reason: "not logged in".to_owned(),
        })
        .expect("serialize");

        assert_eq!(healthy["state"], "reading");
        assert_eq!(healthy["used_percent"], 0.0);
        assert_eq!(failed["state"], "unavailable");
        assert_eq!(failed["kind"], "not_authenticated");
        // The failure carries no percentage at all, so no renderer can read
        // one off it and show a plausible-looking zero.
        assert!(failed.get("used_percent").is_none());
    }

    #[test]
    fn empty_snapshot_reports_never_probed_rather_than_epoch_zero() {
        let snapshot = DriverQuotaSnapshot::default();
        assert!(snapshot.entries.is_empty());
        assert_eq!(snapshot.generated_at_epoch_s, None);
        let wire = serde_json::to_value(&snapshot).expect("serialize");
        assert!(wire.get("generated_at_epoch_s").is_none());
    }

    #[test]
    fn snapshot_round_trips_over_the_wire() {
        let snapshot = DriverQuotaSnapshot {
            entries: vec![
                DriverQuotaEntry {
                    driver: "claude".to_owned(),
                    observed_at_epoch_s: 1_787_000_000,
                    outcome: DriverQuotaOutcome::Reading(DriverQuotaReading {
                        windows: Vec::new(),
                        display_only_reason: None,
                        credits: None,
                        used_percent: 3.0,
                        window: DriverQuotaWindow::Weekly,
                        resets_at_epoch_s: None,
                        resets_at_text: Some("Aug 25 at 7pm (America/Chicago)".to_owned()),
                        source: "claude -p /usage".to_owned(),
                    }),
                },
                DriverQuotaEntry {
                    driver: "codex".to_owned(),
                    observed_at_epoch_s: 1_787_000_001,
                    outcome: DriverQuotaOutcome::Unavailable {
                        kind: DriverQuotaFailureKind::Timeout,
                        reason: "app-server did not answer within 20s".to_owned(),
                    },
                },
            ],
            generated_at_epoch_s: Some(1_787_000_002),
            refresh_throttled: true,
            pending_drivers: vec!["grok".to_owned()],
            history: None,
            refresh_result: None,
            pacing: Vec::new(),
            dispatch: Vec::new(),
        };
        let json = serde_json::to_string(&snapshot).expect("serialize");
        let back: DriverQuotaSnapshot = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, snapshot);
    }

    #[test]
    fn snapshot_without_dispatch_stays_readable() {
        let old = r#"{"entries":[],"refresh_throttled":false}"#;
        let snapshot: DriverQuotaSnapshot = serde_json::from_str(old).unwrap();
        assert!(snapshot.dispatch.is_empty());
    }

    #[test]
    fn dispatch_status_round_trips_over_the_wire() {
        let snapshot = DriverQuotaSnapshot {
            dispatch: vec![
                DriverDispatchStatus::builder()
                    .driver("agy-3p")
                    .explanation("Waiting for a fresh credit check.")
                    .state(DriverDispatchState::WaitingForFreshCredits)
                    .build(),
            ],
            ..Default::default()
        };
        let json = serde_json::to_string(&snapshot).expect("serialize");
        let back: DriverQuotaSnapshot = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, snapshot);
        let wire = serde_json::to_value(&snapshot).expect("serialize");
        assert_eq!(wire["dispatch"][0]["state"], "waiting_for_fresh_credits");
        assert!(wire["dispatch"][0].get("until_epoch_s").is_none());
        for (state, slug) in [
            (DriverDispatchState::PacingHeld, "pacing_held"),
            (DriverDispatchState::CliAdmission, "cli_admission"),
        ] {
            let value = serde_json::to_value(state).unwrap();
            assert_eq!(value, slug);
            let back: DriverDispatchState = serde_json::from_value(value).unwrap();
            assert_eq!(back, state);
        }
    }

    #[test]
    fn failure_kind_slug_round_trips() {
        for kind in [
            DriverQuotaFailureKind::NotInstalled,
            DriverQuotaFailureKind::NotReported,
            DriverQuotaFailureKind::NotAuthenticated,
            DriverQuotaFailureKind::ProbeFailed,
            DriverQuotaFailureKind::Unparseable,
            DriverQuotaFailureKind::Timeout,
        ] {
            assert_eq!(DriverQuotaFailureKind::from_slug(kind.as_str()), Some(kind));
        }
        assert_eq!(DriverQuotaFailureKind::from_slug("unknown"), None);
    }

    #[test]
    fn history_round_trips_over_the_wire() {
        let history = DriverQuotaHistory {
            samples: vec![DriverQuotaEntry {
                driver: "claude".to_owned(),
                observed_at_epoch_s: 1_787_000_000,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading {
                    used_percent: 3.0,
                    window: DriverQuotaWindow::Weekly,
                    resets_at_epoch_s: None,
                    resets_at_text: None,
                    source: "probe".to_owned(),
                    windows: vec![],
                    display_only_reason: None,
                    credits: None,
                }),
            }],
            intervals: vec![
                DriverQuotaHistoryInterval::builder()
                    .driver("claude")
                    .end_epoch_s(1_787_000_900)
                    .end_used_percent(4.0)
                    .start_epoch_s(1_787_000_000)
                    .start_used_percent(3.0)
                    .tokens(
                        crate::CostMeasurement::builder()
                            .agent_active_ms(0)
                            .cache_creation_tokens(0)
                            .cache_read_tokens(0)
                            .estimated_usd_partial(false)
                            .input_tokens(10)
                            .output_tokens(5)
                            .runs_measured(1)
                            .runs_total(1)
                            .runs_unmeasured(0)
                            .runs_zero(0)
                            .total_tokens(15)
                            .build(),
                    )
                    .window(DriverQuotaWindow::Weekly)
                    .build(),
            ],
        };
        let json = serde_json::to_string(&history).expect("serialize");
        let back: DriverQuotaHistory = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, history);
    }

    #[test]
    fn order_covers_every_implemented_driver_exactly_once() {
        use std::collections::BTreeSet;
        let unique: BTreeSet<&str> = DRIVER_QUOTA_ORDER.iter().copied().collect();
        assert_eq!(
            unique.len(),
            DRIVER_QUOTA_ORDER.len(),
            "quota order slugs must be unique"
        );
        let mut alphabetical = DRIVER_QUOTA_ORDER;
        alphabetical.sort_unstable();
        assert_eq!(DRIVER_QUOTA_ORDER, alphabetical, "quota pane order is alphabetical");
        let split: BTreeSet<&str> = crate::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
            .iter()
            .copied()
            .collect();
        assert!(
            unique.is_subset(&split),
            "every quota slug must be a traffic-split driver"
        );
        let extra: Vec<&str> = split.difference(&unique).copied().collect();
        assert_eq!(
            extra,
            [
                crate::DRIVER_SLUG_BEDROCK,
                crate::DRIVER_SLUG_OPENROUTER,
                crate::DRIVER_SLUG_OPENROUTER_ERGO,
            ],
            "bedrock shares the Codex CLI quota and OpenRouter shares are bounded by a dollar limit, \
             so none has a pane row of its own"
        );
    }
}
