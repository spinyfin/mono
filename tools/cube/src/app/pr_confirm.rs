//! Confirming, after a push, what GitHub reports for the PR: its head SHA and
//! whether it merges.
//!
//! GitHub reflects a push in the PR a short while after the branch ref moves,
//! and computes `mergeable` lazily (it reads `null` until it has). Rather than
//! have every caller poll `gh pr view` with `sleep`, `cube pr update` waits a
//! bounded time here and reports what GitHub said. A state GitHub has not
//! settled by the bound is reported as `unknown` — never inferred.
//!
//! Every read is REST (`gh api repos/.../pulls/<n>`), see [`crate::app::gh_pr`].

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::app::gh_pr;
use crate::command_runner::CommandRunner;

/// Runtime kill switch. `0`/`false`/`off`/`no` skips the confirm-and-wait step
/// (restoring the pre-confirmation behaviour: push, verify the branch ref,
/// print the URL); anything else, or unset, leaves it on.
pub(super) const CONFIRM_ENV: &str = "CUBE_PR_CONFIRM";

/// Overrides [`DEFAULT_CONFIRM_TIMEOUT`], in whole seconds.
pub(super) const CONFIRM_TIMEOUT_ENV: &str = "CUBE_PR_CONFIRM_TIMEOUT_SECS";

/// How long to wait for GitHub to report the pushed head and a settled
/// `mergeable`, including the time spent in each GitHub request.
/// Real-push measurements and the margin over their peak are recorded in
/// spinyfin/mono#5224.
pub(super) const DEFAULT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// Gap between reads while waiting.
pub(super) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub(super) struct ConfirmSettings {
    pub(super) enabled: bool,
    pub(super) timeout: Duration,
    pub(super) interval: Duration,
}

impl ConfirmSettings {
    pub(super) fn from_env() -> Self {
        Self {
            enabled: enabled_from_env(std::env::var(CONFIRM_ENV).ok().as_deref()),
            timeout: timeout_from_env(std::env::var(CONFIRM_TIMEOUT_ENV).ok().as_deref()),
            interval: DEFAULT_POLL_INTERVAL,
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(timeout: Duration) -> Self {
        Self {
            enabled: true,
            timeout,
            interval: Duration::ZERO,
        }
    }
}

/// Fail-open parse of the kill switch: only an explicit "off" spelling
/// disables the step.
pub(super) fn enabled_from_env(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// A positive whole number of seconds, else the default.
pub(super) fn timeout_from_env(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_CONFIRM_TIMEOUT, Duration::from_secs)
}

/// What GitHub says about whether the PR merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mergeable {
    /// Serialized as `mergeable`.
    Yes,
    Conflicting,
    Unknown,
}

impl Mergeable {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "mergeable",
            Self::Conflicting => "conflicting",
            Self::Unknown => "unknown",
        }
    }
}

/// How the confirm step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Confirmation {
    /// GitHub reports the pushed head and a settled mergeable state.
    Confirmed,
    /// The bound passed with GitHub still behind or still computing.
    TimedOut,
    /// GitHub could not be read.
    Failed,
    /// Switched off by [`CONFIRM_ENV`].
    Disabled,
}

impl Confirmation {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::TimedOut => "timed_out",
            Self::Failed => "error",
            Self::Disabled => "disabled",
        }
    }
}

/// The result of the confirm step.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct PrConfirmation {
    pub(super) outcome: Confirmation,
    /// The head SHA GitHub last reported for the PR, when it could be read.
    pub(super) github_head: Option<String>,
    /// Whether `github_head` is the commit that was pushed.
    #[builder(default)]
    pub(super) head_confirmed: bool,
    /// Always [`Mergeable::Unknown`] unless `head_confirmed`: mergeability
    /// reported for any other head says nothing about the pushed one.
    #[builder(default = Mergeable::Unknown)]
    pub(super) mergeable: Mergeable,
    /// GitHub's `mergeable_state` (`clean`, `behind`, `dirty`, …), or
    /// `unknown` under the same rule as `mergeable`.
    #[builder(default = "unknown".to_string())]
    pub(super) merge_state: String,
    #[builder(default)]
    pub(super) waited: Duration,
    pub(super) error: Option<String>,
}

impl PrConfirmation {
    pub(super) fn disabled() -> Self {
        Self::builder().outcome(Confirmation::Disabled).build()
    }

    /// Fields merged into the `cube pr update` JSON payload.
    pub(super) fn payload_fields(&self) -> Value {
        json!({
            "confirmation": self.outcome.as_str(),
            "github_head": self.github_head,
            "head_confirmed": self.head_confirmed,
            "mergeable": self.mergeable.as_str(),
            "merge_state": self.merge_state,
            "confirm_waited_ms": u64::try_from(self.waited.as_millis()).unwrap_or(u64::MAX),
            "confirm_error": self.error,
        })
    }

    /// One human-readable line for the default output.
    pub(super) fn summary_line(&self) -> Option<String> {
        let waited = format!("{:.1}s", self.waited.as_secs_f64());
        match self.outcome {
            Confirmation::Disabled => None,
            Confirmation::Confirmed => Some(format!(
                "github: head confirmed, {} (merge state {}), waited {waited}",
                self.mergeable.as_str(),
                self.merge_state
            )),
            Confirmation::TimedOut => Some(format!(
                "github: {} after {waited}; mergeable unknown (merge state {})",
                if self.head_confirmed {
                    "head confirmed but mergeability not yet computed".to_string()
                } else {
                    format!(
                        "head not yet updated (GitHub reports {})",
                        self.github_head.as_deref().unwrap_or("none")
                    )
                },
                self.merge_state
            )),
            Confirmation::Failed => Some(format!(
                "github: state unknown, could not read the PR ({})",
                self.error.as_deref().unwrap_or("unknown error")
            )),
        }
    }
}

/// The observable parts of one PR read.
struct Observation {
    head: Option<String>,
    mergeable: Mergeable,
    merge_state: String,
}

fn observe(info: &Value) -> Observation {
    let mergeable = match info.get("mergeable").and_then(Value::as_bool) {
        Some(true) => Mergeable::Yes,
        Some(false) => Mergeable::Conflicting,
        None => Mergeable::Unknown,
    };
    let merge_state = info
        .get("mergeable_state")
        .and_then(Value::as_str)
        .filter(|_| mergeable != Mergeable::Unknown)
        .unwrap_or("unknown")
        .to_string();
    Observation {
        head: gh_pr::head_sha(info).map(str::to_string),
        mergeable,
        merge_state,
    }
}

/// Wait for GitHub to report `expected_head` as the PR's head and a settled
/// mergeable state, for at most `settings.timeout`.
///
/// Always reads at least once. A read error ends the wait immediately as
/// [`Confirmation::Failed`]: retrying a rate-limited or unreachable API for a
/// minute helps nobody, and the push has already landed.
pub(super) fn confirm_pr_state(
    runner: &dyn CommandRunner,
    cwd: &Path,
    owner_repo: &str,
    number: u64,
    expected_head: &str,
    settings: ConfirmSettings,
) -> PrConfirmation {
    if !settings.enabled {
        return PrConfirmation::disabled();
    }
    let started = Instant::now();
    let mut result = PrConfirmation::builder().outcome(Confirmation::TimedOut).build();
    loop {
        let info = match gh_pr::fetch_pr_json_with_timeout(
            runner,
            cwd,
            owner_repo,
            number,
            settings.timeout.saturating_sub(started.elapsed()),
        ) {
            Ok(info) => info,
            Err(error) => {
                result.outcome = if matches!(error, crate::app::errors::CubeError::CommandTimedOut { .. }) {
                    Confirmation::TimedOut
                } else {
                    Confirmation::Failed
                };
                result.error = Some(error.to_string());
                result.waited = started.elapsed();
                return result;
            }
        };
        let seen = observe(&info);
        let head_confirmed = seen.head.as_deref() == Some(expected_head);
        let settled = head_confirmed && seen.mergeable != Mergeable::Unknown;
        let timed_out = started.elapsed() >= settings.timeout;
        // Mergeability for any other head says nothing about the pushed one.
        let builder = PrConfirmation::builder()
            .outcome(if settled {
                Confirmation::Confirmed
            } else {
                Confirmation::TimedOut
            })
            .maybe_github_head(seen.head)
            .head_confirmed(head_confirmed)
            .waited(started.elapsed());
        result = if head_confirmed {
            builder.mergeable(seen.mergeable).merge_state(seen.merge_state).build()
        } else {
            builder.build()
        };
        if settled || timed_out {
            return result;
        }
        std::thread::sleep(
            settings
                .interval
                .min(settings.timeout.saturating_sub(started.elapsed())),
        );
        if started.elapsed() >= settings.timeout {
            result.waited = started.elapsed();
            return result;
        }
    }
}
