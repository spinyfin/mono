//! Advisory tmux crash detection. Never participates in dispatch admission.

use boss_protocol::EngineHealthIssue;
use boss_tmux::{Tmux, TmuxVersion};
use std::sync::LazyLock;
use tokio::sync::broadcast;

static SERVER_OBSERVATIONS: LazyLock<broadcast::Sender<Tmux>> = LazyLock::new(|| broadcast::channel(64).0);

pub(crate) fn server_observed(tmux: &Tmux) {
    let _ = SERVER_OBSERVATIONS.send(tmux.clone());
}

pub fn subscribe() -> broadcast::Receiver<Tmux> {
    SERVER_OBSERVATIONS.subscribe()
}

pub fn version_warning(source: &str, output: &str) -> Option<EngineHealthIssue> {
    let parsed = TmuxVersion::parse(output).ok();
    let development = output.trim().starts_with("tmux next-");
    let fixed = TmuxVersion { major: 3, minor: 8 };
    // A development build targeting the fixed release may predate its fix.
    let version = parsed.filter(|v| !development || *v > fixed);
    // Introduced by tmux 2bb0b9d6 (first released in 3.3); fixed by
    // 7a816f90 (first released in 3.8). Development names without a
    // numeric version cannot establish whether that fix is present.
    if version.is_some_and(|v| v < (TmuxVersion { major: 3, minor: 3 }) || v >= (TmuxVersion { major: 3, minor: 8 })) {
        return None;
    }
    let detail = if version.is_some() {
        format!("{source} ({output}) has a known focus-event crash that can kill every session at once.")
    } else {
        format!(
            "The version of {source} ({output}) could not be verified; it may have a known focus-event crash that can kill every session at once."
        )
    };
    Some(EngineHealthIssue {
        kind: "tmux_focus_out_crash".to_owned(),
        severity: "warning".to_owned(),
        title: if version.is_some() {
            format!("{source} ({output}) can crash every session — upgrade to 3.8 or newer")
        } else {
            "tmux crash-fix status is unknown — upgrade to 3.8 or newer".to_owned()
        },
        body: format!(
            "{detail} Upgrade with `brew upgrade tmux` to tmux 3.8 or newer. An already-running server keeps its old version: after active work finishes, restart Boss and its tmux server. Boss continues running and detaches viewers before session teardown."
        ),
    })
}

/// Result of asking tmux for its version. A failed probe says nothing about
/// whether the crash fix is present, so it never maps to an upgrade warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionProbe {
    /// tmux answered with this version output.
    Version(String),
    /// No server is running, so there is nothing to check.
    NoServer,
    /// The probe timed out or errored on every attempt.
    Failed(String),
}

const PROBE_ATTEMPTS: u32 = 3;
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const PROBE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);
/// Consecutive failed refreshes (each already retried) before the owner is told the check cannot run.
pub const SUSTAINED_FAILURE_REFRESHES: u32 = 4;

async fn probe_with_retry<F, Fut, E>(
    attempts: u32,
    timeout: std::time::Duration,
    backoff: std::time::Duration,
    mut probe: F,
) -> VersionProbe
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>, E>>,
    E: std::fmt::Display,
{
    let mut reason = String::new();
    for attempt in 0..attempts {
        if attempt > 0 {
            tokio::time::sleep(backoff * attempt).await;
        }
        match tokio::time::timeout(timeout, probe()).await {
            Ok(Ok(Some(output))) => return VersionProbe::Version(output),
            Ok(Ok(None)) => return VersionProbe::NoServer,
            Ok(Err(error)) => reason = format!("version probe failed: {error}"),
            Err(_) => reason = "version probe timed out".to_owned(),
        }
    }
    VersionProbe::Failed(reason)
}

pub async fn probe_installed(tmux: &Tmux) -> VersionProbe {
    probe_with_retry(PROBE_ATTEMPTS, PROBE_TIMEOUT, PROBE_BACKOFF, || async {
        tmux.version_output().await.map(Some)
    })
    .await
}

pub async fn probe_server(tmux: &Tmux) -> VersionProbe {
    probe_with_retry(PROBE_ATTEMPTS, PROBE_TIMEOUT, PROBE_BACKOFF, || {
        tmux.server_version_output()
    })
    .await
}

/// Tracks consecutive probe failures per source so a transient failure raises
/// nothing, while a sustained one raises an accurate "could not check" issue.
#[derive(Debug, Default)]
pub struct ProbeTracker {
    failures: std::collections::HashMap<String, u32>,
}

impl ProbeTracker {
    pub fn evaluate(&mut self, source: &str, probe: VersionProbe, threshold: u32) -> Option<EngineHealthIssue> {
        match probe {
            VersionProbe::Version(output) => {
                self.failures.remove(source);
                version_warning(source, &output)
            }
            VersionProbe::NoServer => {
                self.failures.remove(source);
                None
            }
            VersionProbe::Failed(reason) => {
                let count = self.failures.entry(source.to_owned()).or_insert(0);
                *count += 1;
                (*count >= threshold).then(|| check_failed_issue(source, &reason))
            }
        }
    }
}

pub fn check_failed_issue(source: &str, reason: &str) -> EngineHealthIssue {
    EngineHealthIssue {
        kind: "tmux_version_check_failed".to_owned(),
        severity: "warning".to_owned(),
        title: format!("Couldn't check the {source} version: {reason}"),
        body: format!(
            "Boss could not determine the version of {source} ({reason}), so it cannot tell whether the focus-event crash fix is present. This does not mean tmux is out of date. Boss keeps retrying and clears this automatically once the check succeeds."
        ),
    }
}

/// One-shot check (no history): a failed probe reports "couldn't check", never an upgrade.
pub async fn installed_warning(tmux: &Tmux) -> Option<EngineHealthIssue> {
    ProbeTracker::default().evaluate("Installed tmux", probe_installed(tmux).await, 1)
}

pub async fn server_warning(tmux: &Tmux) -> Option<EngineHealthIssue> {
    ProbeTracker::default().evaluate("Running tmux server", probe_server(tmux).await, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affected_and_unknown_versions_warn_without_a_refusal() {
        for version in [
            "next-3.8",
            "3.3",
            "3.6a",
            "3.7c",
            "master",
            "",
            "3.8garbage",
            "3.8.1",
            "999999.8",
        ] {
            let issue = version_warning("Installed tmux", &format!("tmux {version}")).unwrap();
            assert_eq!(issue.severity, "warning");
            assert!(issue.body.contains("every session at once"));
            assert!(issue.body.contains("brew upgrade tmux"));
        }
        for version in ["3.2", "3.2a", "3.8", "3.8a", "next-3.9", "4.0"] {
            assert!(
                version_warning("Installed tmux", &format!("tmux {version}")).is_none(),
                "{version}"
            );
        }
    }

    fn failed() -> VersionProbe {
        VersionProbe::Failed("version probe timed out".to_owned())
    }

    #[test]
    fn transient_failures_raise_nothing_and_sustained_ones_never_say_upgrade() {
        let mut tracker = ProbeTracker::default();
        for _ in 0..SUSTAINED_FAILURE_REFRESHES - 1 {
            assert!(
                tracker
                    .evaluate("Installed tmux", failed(), SUSTAINED_FAILURE_REFRESHES)
                    .is_none()
            );
        }
        let issue = tracker
            .evaluate("Installed tmux", failed(), SUSTAINED_FAILURE_REFRESHES)
            .unwrap();
        assert_eq!(issue.kind, "tmux_version_check_failed");
        assert!(issue.title.contains("Couldn't check"));
        assert!(issue.title.contains("timed out"));
        assert!(!issue.title.contains("upgrade") && !issue.body.contains("brew upgrade"));
    }

    #[test]
    fn successful_fixed_probe_clears_a_check_failed_issue() {
        let mut tracker = ProbeTracker::default();
        assert!(tracker.evaluate("Installed tmux", failed(), 1).is_some());
        let ok = VersionProbe::Version("tmux 3.8".to_owned());
        assert!(tracker.evaluate("Installed tmux", ok, 1).is_none());
        // The failure streak was reset, so one more failure is below threshold again.
        assert!(tracker.evaluate("Installed tmux", failed(), 2).is_none());
    }

    #[test]
    fn old_version_still_warns_after_failures() {
        let mut tracker = ProbeTracker::default();
        tracker.evaluate("Installed tmux", failed(), 5);
        let issue = tracker
            .evaluate("Installed tmux", VersionProbe::Version("tmux 3.6a".to_owned()), 5)
            .unwrap();
        assert_eq!(issue.kind, "tmux_focus_out_crash");
    }

    #[tokio::test]
    async fn probe_retries_then_succeeds() {
        let calls = std::cell::Cell::new(0);
        let probe = probe_with_retry(
            3,
            std::time::Duration::from_millis(50),
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                let n = calls.get();
                async move {
                    if n == 1 {
                        std::future::pending::<()>().await;
                    }
                    if n == 2 {
                        Err("boom")
                    } else {
                        Ok(Some("tmux 3.8".to_owned()))
                    }
                }
            },
        )
        .await;
        assert_eq!(probe, VersionProbe::Version("tmux 3.8".to_owned()));
        assert_eq!(calls.get(), 3);
    }

    #[tokio::test]
    async fn probe_reports_failure_after_all_attempts() {
        let probe = probe_with_retry(
            2,
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(1),
            || async { Err::<Option<String>, _>("boom") },
        )
        .await;
        assert_eq!(probe, VersionProbe::Failed("version probe failed: boom".to_owned()));
    }
}
