use serde::{Deserialize, Serialize};

/// Feature-flag key controlling all engine-originated GitHub API and `gh` CLI traffic.
pub const GITHUB_API_TRAFFIC_FLAG_NAME: &str = "github_api_traffic";

/// `EngineHealthIssue.kind` emitted whenever runtime GitHub API traffic is paused.
pub const GITHUB_TRAFFIC_PAUSED_ISSUE_KIND: &str = "github_traffic_paused";

/// Engine-side health snapshot returned by
/// [`FrontendEvent::EngineHealthResult`]. The chore that introduced
/// this surface (#699) was triggered by silent summarization failure
/// when `ANTHROPIC_API_KEY` is missing — the macOS app showed nothing,
/// the user only noticed because live-status sentences never appeared.
///
/// `issues` is the structured list the UI renders. It is intentionally
/// extensible: the chore notes other required config (engine socket
/// path, etc.) "likely also applies", so the shape is "report a list
/// of named problems" rather than a one-off boolean.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct EngineHealthReport {
    /// Stamped Boss version of the running engine (`1.0.N` on a
    /// release tag, `1.0.N-dev-<sha>` otherwise, or `unknown` if
    /// unstamped). Same string as `EngineVersionResult.version`.
    #[serde(default)]
    #[builder(default)]
    pub engine_version: String,
    /// Full git commit sha of the running engine (or `unknown`). Same
    /// string as `EngineVersionResult.git_sha`.
    #[serde(default)]
    #[builder(default)]
    pub engine_git_sha: String,
    /// True iff the engine's agent config had an `ANTHROPIC_API_KEY`
    /// at startup. Surfaced as a top-level bit (rather than only via
    /// the `issues` list) so a CLI consumer doing
    /// `boss engine health --json | jq .anthropic_api_key_present`
    /// gets a single boolean without having to grep through the issues
    /// array.
    pub anthropic_api_key_present: bool,
    /// True when dispatch is globally paused. A paused engine will not
    /// dispatch new executions from any source until explicitly resumed via
    /// `SetDispatchPaused { paused: false }`. Surfaced as a top-level field
    /// (in addition to the `issues` list entry) so CLI consumers can check
    /// it with a simple `jq .dispatch_paused`.
    #[serde(default)]
    pub dispatch_paused: bool,
    /// True when automation-originated activity is globally paused. See
    /// `SetAutomationPaused` — independent of `dispatch_paused`. Surfaced
    /// as a top-level field for the same `jq .automation_paused`
    /// convenience `dispatch_paused` provides.
    #[serde(default)]
    pub automation_paused: bool,
    /// Review guides this engine process re-enqueued at startup because
    /// they had failed before start on a different build. `None` when it
    /// re-enqueued nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_reenqueue: Option<ReviewGuideReenqueueSummary>,
    /// Issues the UI should render, in display order (highest priority
    /// first). Empty when the engine is healthy.
    pub issues: Vec<EngineHealthIssue>,
    /// Active driver failure-streak alerts (both pre-start spawn failures and
    /// post-start run failures), one per `(driver, worker kind, phase)`
    /// combination currently at or past the engine's threshold. Each also
    /// appears in `issues` carrying the same facts as prose; this is the
    /// structured form for CLI / `jq` consumers. Empty when no combination is
    /// in a streak.
    #[serde(default)]
    #[builder(default)]
    pub spawn_failure_streaks: Vec<SpawnFailureStreak>,
    /// Active operational conditions aggregated from live engine signals (same
    /// list returned by [`crate::FrontendRequest::GetConditions`]). Empty when
    /// no condition is active.
    #[serde(default)]
    #[builder(default)]
    pub conditions: Vec<EngineCondition>,
    /// Whether the current-conditions feed is enabled. Always `true`; kept on
    /// the wire for clients that treat an absent value as disabled.
    #[serde(default)]
    #[builder(default)]
    pub conditions_enabled: bool,
    /// Most recent startup's post-bind step ledger: named steps with
    /// durations, plus total time from frontend-socket bind to accept-loop
    /// start. `None` until that phase finishes in this process. Surfaced on
    /// `boss engine status --startup-timing --json` so a launch gap can be attributed
    /// without log access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_bind_startup: Option<StartupTimingLedger>,
    /// Completed background steps measured from heal spawn, including dispatch
    /// gate lift. An empty step list means healing is still pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_startup: Option<StartupTimingLedger>,
}

impl EngineHealthReport {
    /// True when engine-originated GitHub API traffic is currently paused.
    pub fn is_github_traffic_paused(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.kind == GITHUB_TRAFFIC_PAUSED_ISSUE_KIND)
    }
}

/// One named step in a startup-phase ledger. `step_ms` is this step's own
/// duration; `since_phase_start_ms` is the running total from the phase's
/// begin.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartupTimingStep {
    pub name: String,
    pub step_ms: u64,
    pub since_phase_start_ms: u64,
}

/// Completed ledger for one startup phase. The engine records `post_bind`
/// (frontend socket bound → accept loop start) so a connected-but-silent
/// launch gap can be attributed from the CLI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartupTimingLedger {
    pub phase: String,
    pub steps: Vec<StartupTimingStep>,
    pub total_ms: u64,
}

/// Kind of a live operational condition reported by the engine.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ConditionKind {
    GithubTrafficPaused,
    DriverCliAdmissionRefused,
    DriverQuotaExhausted,
    DriverQuotaNearLimit,
    DriverCreditState,
    DriverQuotaProbeFailure,
    DriverCredentialFailure,
    DriverSpawnFailureStreak,
    DriverRunFailureStreak,
    DriverRateLimited,
    CiInfrastructureFailure,
    CiStalled,
    InfrastructureUnreachable,
    MergeDetectionStalled,
    HostDiskHeadroom,
    KiroConcurrencyLimited,
    /// Sustained HTTP 429 retry storm on a driver's provider (Bedrock).
    DriverThrottlingStorm,
    /// Estimated month-to-date Bedrock spend is at or above 90% of the monthly dollar limit.
    BedrockBudgetNearLimit,
    /// New Bedrock launches are held because the monthly dollar limit was reached
    /// or spend cannot be established (fail closed).
    BedrockBudgetHeld,
    #[serde(rename = "openrouter_budget_near_limit")]
    OpenRouterBudgetNearLimit,
    #[serde(rename = "openrouter_budget_held")]
    OpenRouterBudgetHeld,
}

impl ConditionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GithubTrafficPaused => "github_traffic_paused",
            Self::DriverCliAdmissionRefused => "driver_cli_admission_refused",
            Self::DriverQuotaExhausted => "driver_quota_exhausted",
            Self::DriverQuotaProbeFailure => "driver_quota_probe_failure",
            Self::DriverCreditState => "driver_credit_state",
            Self::DriverQuotaNearLimit => "driver_quota_near_limit",
            Self::DriverCredentialFailure => "driver_credential_failure",
            Self::DriverSpawnFailureStreak => "driver_spawn_failure_streak",
            Self::DriverRunFailureStreak => "driver_run_failure_streak",
            Self::DriverRateLimited => "driver_rate_limited",
            Self::CiInfrastructureFailure => "ci_infrastructure_failure",
            Self::CiStalled => "ci_stalled",
            Self::InfrastructureUnreachable => "infrastructure_unreachable",
            Self::MergeDetectionStalled => "merge_detection_stalled",
            Self::HostDiskHeadroom => "host_disk_headroom",
            Self::KiroConcurrencyLimited => "kiro_concurrency_limited",
            Self::DriverThrottlingStorm => "driver_throttling_storm",
            Self::BedrockBudgetNearLimit => "bedrock_budget_near_limit",
            Self::BedrockBudgetHeld => "bedrock_budget_held",
            Self::OpenRouterBudgetNearLimit => "openrouter_budget_near_limit",
            Self::OpenRouterBudgetHeld => "openrouter_budget_held",
        }
    }
}

impl std::fmt::Display for ConditionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Scope of an [`EngineCondition`]: driver, host, repo, or queue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(tag = "kind", content = "target", rename_all = "snake_case")]
pub enum ConditionScope {
    Driver(String),
    Host(String),
    Repo(String),
    Queue(String),
}

impl ConditionScope {
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Driver(_) => "driver",
            Self::Host(_) => "host",
            Self::Repo(_) => "repo",
            Self::Queue(_) => "queue",
        }
    }

    pub fn target(&self) -> &str {
        match self {
            Self::Driver(t) | Self::Host(t) | Self::Repo(t) | Self::Queue(t) => t,
        }
    }
}

impl std::fmt::Display for ConditionScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.kind_str(), self.target())
    }
}

/// One live, engine-known operational condition aggregated from runtime and
/// database signals. Expires automatically when its backing signal clears.
#[derive(bon::Builder, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[builder(on(String, into))]
pub struct EngineCondition {
    pub kind: ConditionKind,
    pub scope: ConditionScope,
    /// Unix epoch seconds when this condition first became active.
    pub since_epoch_s: i64,
    /// Unix epoch seconds when this condition's signal was last observed.
    pub last_seen_epoch_s: i64,
    /// Concrete engine evidence backing this condition.
    pub evidence: String,
    /// Recommended handling for coordinators while this condition is active.
    pub recommended_handling: String,
    /// Engine observations for the closed list of fleet-review conditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_evidence: Option<FleetConditionEvidence>,
}

/// Structured observations; never populated from a worker's proposed explanation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FleetConditionEvidence {
    InfrastructureUnreachable {
        host_id: String,
        endpoint: String,
        waiting_items: usize,
    },
    CiStalled {
        waiting_pr_urls: Vec<String>,
        auto_retried_prs: usize,
    },
    MergeDetectionStalled {
        consecutive_abandoned: u32,
        unfinished_items: usize,
    },
}

/// Which stage of worker execution a [`SpawnFailureStreak`] observed failing.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FailureStreakPhase {
    /// Failed during spawn or spawn confirmation before a worker started its
    /// first turn.
    #[default]
    PreStart,
    /// Started successfully and then ended in a failure state (`failed`,
    /// `orphaned`, or `abandoned`) across multiple work items.
    PostStart,
}

/// One fleet-level alert: a (driver, worker kind) combination has failed
/// `consecutive_failures` times in a row (either pre-start during spawn /
/// confirmation, or post-start across multiple work items), with no successful
/// run in between. Raised by the engine at its streak threshold, updated in
/// place on every further failure, and dropped from the report on the
/// combination's next success.
#[derive(bon::Builder, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[builder(on(String, into))]
pub struct SpawnFailureStreak {
    /// Driver slug the failing runs resolved to (e.g. `codex`, `agy`).
    pub driver: String,
    /// Worker kind label (`standard`, `reviewer`, `triage`,
    /// `answer-agent`, `review-guide`, `progression`).
    pub worker_kind: String,
    /// Consecutive failures since the combination's last success.
    /// The current count, never a capped or deduplicated one.
    pub consecutive_failures: u32,
    /// Unix epoch seconds of the first failure in this streak.
    pub first_failure_epoch_s: i64,
    /// Unix epoch seconds of the most recent failure in this streak.
    pub latest_failure_epoch_s: i64,
    /// Full error chain of the most recent failure, untruncated.
    pub latest_error: String,
    /// Execution whose failure produced `latest_error`.
    pub latest_execution_id: String,
    /// Ordered audit of the post-start executions counted and their failure classification.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub counted_runs: Vec<String>,
    /// Whether this streak is pre-start (spawn/confirmation) or post-start
    /// (runs that started and then failed). Defaults to `PreStart` for
    /// backward compatibility with payloads that predate post-start streaks.
    #[serde(default)]
    #[builder(default)]
    pub phase: FailureStreakPhase,
    /// Number of distinct work items spanned by the failing runs in this
    /// streak, populated for post-start streaks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct_work_items: Option<u32>,
}

/// What the startup pass that retries pre-start-failed review guides did.
/// Shared by the engine health report and `bossctl live-status debug`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewGuideReenqueueSummary {
    /// Build identity of the engine that ran the pass.
    pub build: String,
    /// Number of guides re-enqueued (`pr_urls.len()`).
    pub count: usize,
    /// The PRs whose guides were re-enqueued.
    pub pr_urls: Vec<String>,
}

/// One UI-actionable engine-health issue. Carries pre-rendered title
/// and body strings so the macOS app can show the banner without
/// translating engine state into prose at the call site. The engine
/// owns the wording; the UI owns the styling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EngineHealthIssue {
    /// Stable lowercase snake_case kind identifier. The UI uses this
    /// as a styling / icon / dismissal-state key. Initial values:
    /// - `missing_anthropic_api_key` — engine started without an
    ///   `ANTHROPIC_API_KEY`; summarizer cannot succeed.
    pub kind: String,
    /// `"error"` (a user-visible feature is broken) or `"warning"`
    /// (a background feature is degraded). The banner styling keys
    /// off this so an error renders in red and a warning in amber.
    pub severity: String,
    /// One-line title rendered inline in the banner.
    pub title: String,
    /// Multi-line body with the remediation steps (e.g. which env var
    /// to set and where to restart). The UI wraps and renders verbatim.
    pub body: String,
}

#[cfg(test)]
mod tests {
    use super::ConditionKind;

    #[test]
    fn openrouter_condition_kinds_serialize_as_str() {
        for kind in [
            ConditionKind::OpenRouterBudgetNearLimit,
            ConditionKind::OpenRouterBudgetHeld,
        ] {
            let encoded = serde_json::to_value(kind).expect("serialize condition kind");
            assert_eq!(encoded.as_str(), Some(kind.as_str()));
            let decoded: ConditionKind = serde_json::from_value(encoded).expect("deserialize condition kind");
            assert_eq!(decoded, kind);
        }
    }
}
