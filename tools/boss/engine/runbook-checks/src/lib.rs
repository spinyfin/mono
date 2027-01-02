//! Read-only runbook check runner, active-build poller, and v1 TestFlight check adapters.
//!
//! Only this crate produces [`boss_engine_storage_values::runbook::RunbookCheckResult`]
//! values for `WorkDb::record_runbook_check`. Every evaluation checks
//! `RUNBOOK_SURFACE` before touching any external service or persisting results.
//!
//! v1 supports `engine_state`, `asc_api`, `buildkite_api`, `apple_signing_files`,
//! `composite`, and `none`. Executable probes (`command_probe`, `ssh_probe`) and
//! shell actions are rejected by `boss-runbook-format` and refused here.

pub mod apple_signing;
pub mod asc_api;
pub mod buildkite_api;
pub mod engine_state;
pub mod poller;
pub mod redact;
pub mod runner;
mod step_locks;

use std::time::Duration;

use boss_engine_storage_values::runbook::{CheckOutcome, CheckReason, StepEvidenceDetail};

pub use apple_signing::{AppleSigningEvaluator, evaluate_signing_facts};
pub use asc_api::{
    AscApiAdapter, AscBuildSummary, AscClient, AscJwtSource, AscResponse, DEFAULT_ASC_TIMEOUT, MAX_ASC_TIMEOUT,
    TestflightJwtSource,
};
pub use buildkite_api::{
    BuildkiteApiAdapter, BuildkiteBuildSummary, BuildkiteClient, DEFAULT_BUILDKITE_API_BASE, DEFAULT_BUILDKITE_TIMEOUT,
    MAX_BUILDKITE_TIMEOUT, SecretPolicyStatus, secret_policy_admits_pipeline,
};
pub use engine_state::{BossFullVersion, EngineStateAdapter, parse_boss_full_version};
pub use poller::{
    ActiveBuildPoller, DEFAULT_MAX_POLL_DURATION, POLL_BACKOFF_STEPS, PollTarget, PollTargetKey, next_poll_delay,
};
pub use redact::{MAX_BASE64_RUN_LEN, scrub};
pub use runner::{
    CheckRunner, CheckRunnerConfig, DEFAULT_CHECK_TIMEOUT, DEFAULT_FRESHNESS_WINDOW, MAX_CHECK_TIMEOUT,
    MAX_CONCURRENT_CHECKS_PER_RUN, RunCheckRequest, RunCheckResponse,
};

/// Why a check evaluation was requested.
///
/// Controls both the `NotYetPresent` -> `READY` vs `FAILED` policy and whether
/// the 30s on-open freshness cache applies:
/// - Only [`CheckTriggerReason::Explicit`] and [`CheckTriggerReason::PostAction`]
///   may turn `NotYetPresent` ("not set up yet") into `FAILED`.
/// - Only [`CheckTriggerReason::OnOpen`] may reuse cached results within the
///   30s freshness window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTriggerReason {
    /// Automatic check when opening a runbook or entering Needs Attention.
    OnOpen,
    /// Single-step check after refocusing Boss from an external portal link.
    Refocus,
    /// Single-step check after a runbook terminal command exited cleanly (0).
    TerminalCommandFinished,
    /// Explicit owner click on **Check now** or **Check all**.
    Explicit,
    /// Automatic verification after a step action or local submission finished.
    PostAction,
}

impl CheckTriggerReason {
    /// Map to the storage-layer reason controlling `NotYetPresent` transitions.
    pub fn storage_reason(self) -> CheckReason {
        match self {
            Self::Explicit => CheckReason::Explicit,
            Self::PostAction => CheckReason::PostAction,
            Self::OnOpen | Self::Refocus | Self::TerminalCommandFinished => CheckReason::Passive,
        }
    }

    /// Whether this trigger may reuse a recent check result within the freshness window.
    pub fn uses_freshness_cache(self) -> bool {
        matches!(self, Self::OnOpen)
    }

    /// Whether this trigger follows a completed action, so it must be answered
    /// by an observation that starts after the request.
    pub fn follows_action(self) -> bool {
        matches!(self, Self::PostAction | Self::TerminalCommandFinished | Self::Refocus)
    }

    /// Short human-readable suffix for quiet passive baseline evidence.
    pub fn passive_suffix(self) -> &'static str {
        match self {
            Self::OnOpen => "checked on open",
            Self::Refocus => "checked on return to Boss",
            Self::TerminalCommandFinished => "checked after your command",
            Self::Explicit => "checked on request",
            Self::PostAction => "checked after action",
        }
    }
}

/// An in-flight build observed by a check that should be polled boundedly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollHint {
    BuildkiteBuild {
        org: String,
        pipeline: String,
        build_number: u64,
    },
    AscBuild {
        app_id: String,
        build_number: u64,
    },
}

/// Structured output returned by a single check adapter evaluation before scrubbing.
#[derive(Debug, Clone)]
pub struct CheckEvaluation {
    pub outcome: CheckOutcome,
    pub summary: String,
    pub detail: Option<StepEvidenceDetail>,
    pub poll_hints: Vec<PollHint>,
}

impl CheckEvaluation {
    pub fn in_progress(summary: impl Into<String>) -> Self {
        Self {
            outcome: CheckOutcome::InProgress,
            summary: summary.into(),
            detail: None,
            poll_hints: Vec::new(),
        }
    }

    pub fn pass(summary: impl Into<String>) -> Self {
        Self {
            outcome: CheckOutcome::Pass,
            summary: summary.into(),
            detail: None,
            poll_hints: Vec::new(),
        }
    }

    pub fn pass_with_detail(summary: impl Into<String>, detail: StepEvidenceDetail) -> Self {
        Self {
            outcome: CheckOutcome::Pass,
            summary: summary.into(),
            detail: Some(detail),
            poll_hints: Vec::new(),
        }
    }

    pub fn not_yet_present(summary: impl Into<String>) -> Self {
        Self {
            outcome: CheckOutcome::NotYetPresent,
            summary: summary.into(),
            detail: None,
            poll_hints: Vec::new(),
        }
    }

    pub fn fail_malformed(summary: impl Into<String>) -> Self {
        Self {
            outcome: CheckOutcome::FailMalformed,
            summary: summary.into(),
            detail: None,
            poll_hints: Vec::new(),
        }
    }

    pub fn with_poll_hints(mut self, poll_hints: Vec<PollHint>) -> Self {
        self.poll_hints = poll_hints;
        self
    }

    pub fn with_detail(mut self, detail: Option<StepEvidenceDetail>) -> Self {
        self.detail = detail;
        self
    }
}

/// Resolve the effective timeout for a check specification, clamped to `[1ms, max]`.
pub fn clamp_timeout(requested: Option<Duration>, default: Duration, max: Duration) -> Duration {
    requested.unwrap_or(default).max(Duration::from_millis(1)).min(max)
}

/// Returned by adapters when `RUNBOOK_SURFACE` is turned off before an external request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunbookSurfaceDisabled;

impl std::fmt::Display for RunbookSurfaceDisabled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RUNBOOK_SURFACE is disabled")
    }
}

impl std::error::Error for RunbookSurfaceDisabled {}

/// Returned when a transient transport error, timeout, 429, or 5xx prevents checking.
///
/// Unavailable checks must never be recorded as step failures or regressions and
/// must not cancel armed active-build polls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckUnavailableError(pub String);

impl std::fmt::Display for CheckUnavailableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckUnavailableError {}

/// HTTP statuses that represent transient service unavailability rather than a failed check.
pub fn is_unavailable_http_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

/// Optional predicate checked by adapters immediately before issuing each external HTTP request.
pub type SurfaceGuard = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// Validate that a `buildkite` or `asc` URL uses the hardcoded HTTPS origin.
/// Custom origins are permitted only via explicit client configuration in tests.
pub(crate) fn join_api_url(base: &str, path_and_query: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        path_and_query.starts_with('/'),
        "check endpoint path must start with '/': {path_and_query}"
    );
    anyhow::ensure!(
        !path_and_query.contains("://") && !path_and_query.starts_with("//"),
        "check endpoint must be a relative API path, not a URL: {path_and_query}"
    );
    Ok(format!("{}{}", base.trim_end_matches('/'), path_and_query))
}

/// Extract the numeric `pinned_build_number` recorded by an action claim note, if present.
pub(crate) fn extract_pinned_build_number(claim_note: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(claim_note).ok()?;
    let raw = value.get("pinned_build_number")?;
    raw.as_u64()
        .or_else(|| raw.as_str().and_then(|s| s.parse::<u64>().ok()))
        .filter(|n| *n > 0)
}
