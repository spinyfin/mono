//! Detection of the installed `claude` CLI version and whether it is newer
//! than the version the running coordinator session launched with.

use std::time::Duration;

use crate::work::{CoordinatorTmuxRecord, WorkDb};

/// Dependency-injected probe for the installed `claude` binary's version,
/// mirroring the `Tmux` injection this module already uses elsewhere.
/// Threading this in (rather than `start_new` shelling out directly) keeps
/// every lifecycle function in this module hermetic under test — see
/// [`RealClaudeVersionProbe`] for the production implementation and
/// [`coordinator_update_available`] for why the *comparison* is a separate,
/// fully pure function.
#[async_trait::async_trait]
pub trait ClaudeVersionProbe: Send + Sync {
    async fn probe(&self) -> Option<String>;
}

/// Production probe: shells out to `claude --version` with a bounded
/// timeout. See [`probe_installed_claude_version`].
pub struct RealClaudeVersionProbe;

#[async_trait::async_trait]
impl ClaudeVersionProbe for RealClaudeVersionProbe {
    async fn probe(&self) -> Option<String> {
        probe_installed_claude_version().await
    }
}

/// An adopted session that predates version tracking has no trustworthy
/// launch-version evidence. Seed it from a single current probe so this
/// upgrade cycle fails closed; later upgrades compare against that honest
/// baseline. This mirrors `seed_prompt_nudge_baseline`: best effort probe,
/// durable seed, and never overwrite an existing baseline. A failed probe
/// yields no information at all, so nothing is written and the next
/// adoption retries — writing an empty value here would be indistinguishable
/// from a real baseline and would permanently block future seeding attempts
/// (see `coordinator_tmux_claude_version_is_missing`'s doc comment: an empty
/// value is intentionally *not* treated as missing).
pub(super) async fn seed_claude_version_baseline_if_missing(
    work_db: &WorkDb,
    instance_id: &str,
    record: &mut CoordinatorTmuxRecord,
    version_probe: &dyn ClaudeVersionProbe,
) {
    if record.driver != crate::work::CoordinatorDriver::Claude {
        return;
    }
    let is_missing = match work_db.coordinator_tmux_claude_version_is_missing_for_instance(instance_id) {
        Ok(is_missing) => is_missing,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator claude version baseline: failed to check whether a baseline is missing"
            );
            return;
        }
    };
    if !is_missing {
        return;
    }
    let Some(current_version) = version_probe.probe().await else {
        return;
    };
    match work_db.seed_coordinator_tmux_claude_version_if_absent_for_instance(instance_id, Some(&current_version)) {
        Ok(seeded) => {
            if seeded {
                record.launched_claude_version = Some(current_version);
            }
        }
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator claude version baseline: failed to seed baseline for adopted session"
            );
        }
    }
}

/// Parse `claude --version` stdout, e.g. `"2.1.237 (Claude Code)\n"` — the
/// first whitespace-separated token, when it is a dotted run of digits.
/// An optional leading `v` is stripped (`"v2.1.332"` parses as `"2.1.332"`).
/// Mirrors the soft-parse shape `conformance::version_pin::parse_codex_version`
/// uses for `codex` (which instead takes the *last* token; the two CLIs put
/// the version in different positions).
pub(crate) fn parse_claude_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().next()?.trim();
    let token = line.split_whitespace().next()?;
    let version = token.strip_prefix('v').unwrap_or(token);
    let looks_like_semver = !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    looks_like_semver.then(|| version.to_owned())
}

/// Bound on how long the version probe may block a tokio worker thread
/// before giving up. Both call sites (`start_new`, the attach path) are
/// async, so an un-timed `claude` invocation — a hung wrapper script, a
/// stalled filesystem, a node startup that never returns — would otherwise
/// park a worker indefinitely.
const CLAUDE_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Probe the `claude` binary on `PATH` for its version. Best-effort and
/// silent on any failure (binary absent, non-zero exit, unparseable output,
/// or timeout) — a coordinator session must never fail to launch because
/// this probe did, and a failed probe must read as "can't tell", never "no
/// update". Uses `tokio::process::Command` (not `std::process::Command`)
/// because both call sites run on the async attach/creation path.
async fn probe_installed_claude_version() -> Option<String> {
    let output = tokio::time::timeout(
        CLAUDE_VERSION_PROBE_TIMEOUT,
        tokio::process::Command::new("claude").arg("--version").output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_claude_version(&String::from_utf8_lossy(&output.stdout))
}

/// Compare two `claude --version` strings as dotted numeric tuples (e.g.
/// `"2.1.237"`). `true` only when both parse in that shape and `installed`
/// is strictly greater component-wise — an unparseable, equal, or older
/// version returns `false` rather than guessing which way a mismatched
/// shape should be read.
fn is_strictly_newer(installed: &str, running: &str) -> bool {
    fn parts(v: &str) -> Option<Vec<u64>> {
        v.split('.').map(|p| p.parse::<u64>().ok()).collect()
    }
    match (parts(installed), parts(running)) {
        (Some(installed), Some(running)) => installed > running,
        _ => false,
    }
}

/// The installed `claude` version, but only when it is confidently newer
/// than the one this coordinator session actually launched with. `None`
/// covers "no update available", "can't tell" (no recorded launch version,
/// probe failed, either version unparseable) and a downgrade alike — the
/// caller must never distinguish those and must never render an "up to
/// date" state from this. Deliberately pure — `installed` is resolved by
/// the caller (see `probe_installed_claude_version`/[`ClaudeVersionProbe`]),
/// so this is directly testable without spawning a real process.
pub fn coordinator_update_available(record: &CoordinatorTmuxRecord, installed: Option<&str>) -> Option<String> {
    if record.driver != crate::work::CoordinatorDriver::Claude {
        return None;
    }
    let running = record.launched_claude_version.as_deref()?;
    let installed = installed?;
    is_strictly_newer(installed, running).then_some(installed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::COORDINATOR_SESSION_NAME;
    use super::*;

    // --- claude version probe / comparison ---

    #[test]
    fn parses_claude_version_line() {
        assert_eq!(
            parse_claude_version("2.1.237 (Claude Code)\n"),
            Some("2.1.237".to_owned())
        );
    }

    #[test]
    fn rejects_unparseable_version_output() {
        assert_eq!(parse_claude_version(""), None);
        assert_eq!(parse_claude_version("\n"), None);
        assert_eq!(parse_claude_version("command not found\n"), None);
        assert_eq!(
            parse_claude_version("v2.1.237\n"),
            Some("2.1.237".to_owned()),
            "optional leading 'v' is stripped"
        );
    }

    #[test]
    fn detects_strictly_newer_installed_version() {
        assert!(is_strictly_newer("2.1.238", "2.1.237"));
        assert!(is_strictly_newer("2.2.0", "2.1.237"));
        assert!(is_strictly_newer("3.0.0", "2.9.999"));
    }

    #[test]
    fn does_not_report_newer_for_equal_older_or_unparseable_versions() {
        assert!(!is_strictly_newer("2.1.237", "2.1.237"), "equal versions are not newer");
        assert!(
            !is_strictly_newer("2.1.0", "2.1.237"),
            "an older installed version is not newer"
        );
        assert!(
            !is_strictly_newer("2.1.237", "not-a-version"),
            "an unparseable running version can't be compared"
        );
        assert!(
            !is_strictly_newer("not-a-version", "2.1.237"),
            "an unparseable installed version can't be compared"
        );
    }

    fn record_with_launched_version(launched: Option<&str>) -> CoordinatorTmuxRecord {
        CoordinatorTmuxRecord::builder()
            .session_name(COORDINATOR_SESSION_NAME)
            .spawn_token("token")
            .spawn_state("created")
            .model("opus")
            .maybe_launched_claude_version(launched.map(str::to_owned))
            .build()
    }

    #[test]
    fn coordinator_update_available_reports_a_confidently_newer_installed_version() {
        let record = record_with_launched_version(Some("2.1.237"));
        assert_eq!(
            coordinator_update_available(&record, Some("2.1.238")),
            Some("2.1.238".to_owned())
        );
    }

    #[test]
    fn coordinator_update_available_is_none_without_evidence() {
        let up_to_date = record_with_launched_version(Some("2.1.237"));
        assert_eq!(coordinator_update_available(&up_to_date, Some("2.1.237")), None);
        assert_eq!(coordinator_update_available(&up_to_date, None), None, "probe failed");

        let no_recorded_launch = record_with_launched_version(None);
        assert_eq!(
            coordinator_update_available(&no_recorded_launch, Some("2.1.238")),
            None,
            "no recorded launch version means no baseline to compare against"
        );
    }
}
