//! Parse a failing CI job log into a bounded JSON snapshot the CI-fix
//! revision brief can render, and format that snapshot as markdown.
//!
//! Gathering is best-effort: a fetch or parse miss becomes
//! `{"ok":false,"reason":...}` rather than an error, so minting a revision
//! never blocks on this path.

use std::collections::BTreeMap;

use boss_github::RequiredCheckFailure;
use serde::{Deserialize, Serialize};

use super::{CiLogReaderFactory, tail_lines};

/// Jobs parsed into one brief. Extra jobs beyond this are omitted.
pub const MAX_JOBS: usize = 4;
/// Bazel (or other) targets quoted per brief.
pub const MAX_TARGETS: usize = 8;
/// Lines of decisive error kept per target.
pub const MAX_ERROR_LINES: usize = 24;
/// Characters of decisive error kept per target.
pub const MAX_ERROR_CHARS: usize = 1500;
/// Hard cap on the rendered detailed-failure markdown section.
pub const MAX_BRIEF_CHARS: usize = 8192;
/// Trailing log lines stored as the control `log_excerpt`.
pub const CONTROL_EXCERPT_LINES: usize = 100;

/// JSON stored on `ci_remediations.failure_detail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureDetail {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<JobDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_same_check: Vec<RecentCheckFailure>,
}

/// One failing check/job the engine could name at mint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct JobDetail {
    pub name: String,
    pub conclusion: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub targets: Vec<TargetDetail>,
}

/// One failing Bazel (or similar) target parsed from a job log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDetail {
    pub label: String,
    /// `FAIL`, `TIMEOUT`, `BUILD_ERROR`, or `FLAKY`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// How often the same check name failed recently in this engine's own
/// `ci_remediations` rows — a cheap local flakiness signal, not a
/// Buildkite history query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentCheckFailure {
    pub name: String,
    pub prior_failures: u64,
}

impl FailureDetail {
    pub fn fallback(reason: &str) -> Self {
        Self {
            ok: false,
            reason: Some(reason.to_owned()),
            jobs: Vec::new(),
            recent_same_check: Vec::new(),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"ok":false,"reason":"serialize_failed"}"#.to_owned())
    }

    pub fn from_json(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }
}

/// Result of collecting logs at mint: the first job's full log (for the
/// control 100-line tail) and the JSON snapshot for the treatment brief.
pub struct CollectedFailureDetail {
    pub first_full_log: Option<String>,
    pub json: String,
}

/// Fetch up to [`MAX_JOBS`] failing-job logs, parse them, and return both
/// the first full log (so the caller can store today's control excerpt)
/// and the JSON snapshot. Never errors: a total miss is a fallback JSON.
pub async fn collect_failure_detail(
    failures: &[RequiredCheckFailure],
    make_reader: CiLogReaderFactory,
    recent_same_check: Vec<RecentCheckFailure>,
) -> CollectedFailureDetail {
    let with_jobs: Vec<&RequiredCheckFailure> = failures
        .iter()
        .filter(|f| f.provider_job_id.as_deref().is_some_and(|id| !id.is_empty()))
        .take(MAX_JOBS)
        .collect();
    if with_jobs.is_empty() {
        if failures.is_empty() {
            return CollectedFailureDetail {
                first_full_log: None,
                json: FailureDetail::fallback("no_job_id").to_json(),
            };
        }
        // Checks exist but none carried a job id. Still record the names
        // so a treated brief can name the checks even without a log.
        let jobs = failures.iter().take(MAX_JOBS).map(job_from_check).collect::<Vec<_>>();
        return CollectedFailureDetail {
            first_full_log: None,
            json: FailureDetail {
                ok: true,
                reason: None,
                jobs,
                recent_same_check,
            }
            .to_json(),
        };
    }

    let mut jobs = Vec::new();
    let mut first_full_log = None;
    for failure in with_jobs {
        let job_id = failure.provider_job_id.as_deref().unwrap_or("");
        let reader = make_reader(failure.provider, &failure.target_url);
        match reader.read_log_full(job_id).await {
            Ok(log) if !log.is_empty() => {
                if first_full_log.is_none() {
                    first_full_log = Some(log.clone());
                }
                jobs.push(parse_job(failure, &log));
            }
            Ok(_) | Err(_) => {
                jobs.push(job_from_check(failure));
            }
        }
    }

    let json = if first_full_log.is_none() && jobs.iter().all(|j| j.targets.is_empty() && j.agent.is_none()) {
        FailureDetail::fallback("log_fetch_failed").to_json()
    } else {
        FailureDetail {
            ok: true,
            reason: None,
            jobs,
            recent_same_check,
        }
        .to_json()
    };
    CollectedFailureDetail { first_full_log, json }
}

fn job_from_check(failure: &RequiredCheckFailure) -> JobDetail {
    JobDetail {
        name: failure.name.clone(),
        conclusion: failure.conclusion.clone(),
        url: failure.target_url.clone(),
        job_id: failure.provider_job_id.clone(),
        provider: provider_name(failure.provider),
        agent: None,
        os: None,
        targets: Vec::new(),
    }
}

fn provider_name(provider: boss_github::CiProvider) -> String {
    match provider {
        boss_github::CiProvider::Buildkite => "buildkite".into(),
        boss_github::CiProvider::GithubActions => "github_actions".into(),
        boss_github::CiProvider::Other => "other".into(),
    }
}

/// Parse one job log into a [`JobDetail`]. Public for unit tests.
pub fn parse_job(failure: &RequiredCheckFailure, log: &str) -> JobDetail {
    let (agent, os) = parse_agent_os(log);
    let targets = parse_targets(log);
    JobDetail {
        name: failure.name.clone(),
        conclusion: failure.conclusion.clone(),
        url: failure.target_url.clone(),
        job_id: failure.provider_job_id.clone(),
        provider: provider_name(failure.provider),
        agent,
        os,
        targets,
    }
}

fn parse_agent_os(log: &str) -> (Option<String>, Option<String>) {
    let head: Vec<&str> = log.lines().take(80).collect();
    let mut agent = None;
    let mut os = None;
    for line in &head {
        let lower = line.to_ascii_lowercase();
        if agent.is_none()
            && let Some(value) = capture_after(&lower, line, &["runner name:", "agent:", "running on "])
        {
            agent = Some(trim_token(&value));
        }
        if os.is_none() {
            if let Some(value) = capture_after(&lower, line, &["runner os:", "operating system:", "os:"]) {
                os = Some(trim_token(&value));
            } else if lower.contains("darwin") || lower.contains("macos") {
                os = Some("macos".into());
            } else if lower.contains("linux") {
                os = Some("linux".into());
            } else if lower.contains("windows") {
                os = Some("windows".into());
            }
        }
        if agent.is_some() && os.is_some() {
            break;
        }
    }
    (agent, os)
}

fn capture_after(lower: &str, original: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(idx) = lower.find(key) {
            let rest = original.get(idx + key.len()..)?.trim();
            if !rest.is_empty() {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

fn trim_token(value: &str) -> String {
    value
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '`')
        .split_whitespace()
        .next()
        .unwrap_or(value)
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.')
        .to_owned()
}

fn parse_targets(log: &str) -> Vec<TargetDetail> {
    let lines: Vec<&str> = log.lines().collect();
    let mut found: Vec<(usize, String, String)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if let Some((status, label)) = target_from_line(line)
            && !found.iter().any(|(_, existing, _)| existing == &label)
        {
            found.push((i, label, status));
            if found.len() >= MAX_TARGETS {
                break;
            }
        }
    }
    found
        .into_iter()
        .map(|(i, label, status)| TargetDetail {
            error: excerpt_around(&lines, i),
            label,
            status,
        })
        .collect()
}

fn target_from_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    for (prefix, status) in [
        ("FAIL:", "FAIL"),
        ("FAILED:", "FAIL"),
        ("TIMEOUT:", "TIMEOUT"),
        ("FLAKY:", "FLAKY"),
        ("ERROR:", "BUILD_ERROR"),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && let Some(label) = first_bazel_label(rest)
        {
            return Some((status.to_owned(), label));
        }
    }
    if let Some(label) = first_bazel_label(trimmed) {
        let upper = trimmed.to_ascii_uppercase();
        if upper.contains(" TIMEOUT") || upper.contains("(TIMEOUT") {
            return Some(("TIMEOUT".into(), label));
        }
        if upper.contains(" FLAKY") {
            return Some(("FLAKY".into(), label));
        }
        if upper.contains(" FAILED") || upper.contains(" FAIL") {
            return Some(("FAIL".into(), label));
        }
    }
    None
}

fn first_bazel_label(s: &str) -> Option<String> {
    let start = s.find("//")?;
    let rest = &s[start..];
    let label: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '_' | '.' | '-' | '+'))
        .collect();
    if label.contains(':') { Some(label) } else { None }
}

fn excerpt_around(lines: &[&str], start: usize) -> Option<String> {
    let mut body = Vec::new();
    let mut chars = 0usize;
    for line in lines.iter().skip(start).take(MAX_ERROR_LINES) {
        if body.len() > 1 && target_from_line(line).is_some() {
            break;
        }
        if body.len() > 3 && line.is_empty() && body.last().is_some_and(|s: &String| s.is_empty()) {
            break;
        }
        let remaining = MAX_ERROR_CHARS.saturating_sub(chars);
        if remaining == 0 {
            break;
        }
        if line.len() > remaining {
            body.push(format!("{}…", &line[..remaining]));
            break;
        }
        chars += line.len() + 1;
        body.push((*line).to_owned());
    }
    let text = body.join("\n");
    let text = text.trim();
    if text.is_empty() { None } else { Some(text.to_owned()) }
}

/// Render the treatment brief section. Returns `None` when the snapshot is
/// missing, malformed, or a recorded fallback — the caller then keeps today's
/// control checks + excerpt.
pub fn format_detailed_brief(json: &str) -> Option<String> {
    let detail = FailureDetail::from_json(json)?;
    if !detail.ok {
        return None;
    }
    let mut out = String::from("### Detailed failure\n\n");
    if detail.jobs.is_empty() {
        out.push_str("_No failing job could be named. Use `gh pr checks` to enumerate required checks._\n\n");
    }
    for job in &detail.jobs {
        out.push_str(&format!(
            "- `{name}` — {conclusion} ({provider}): {url}",
            name = job.name,
            conclusion = job.conclusion,
            provider = job.provider,
            url = job.url,
        ));
        if let Some(job_id) = job.job_id.as_deref() {
            out.push_str(&format!(" (job `{job_id}`)"));
        }
        out.push('\n');
        match (&job.agent, &job.os) {
            (Some(agent), Some(os)) => out.push_str(&format!("  host/agent: `{agent}`; OS: `{os}`\n")),
            (Some(agent), None) => out.push_str(&format!("  host/agent: `{agent}`\n")),
            (None, Some(os)) => out.push_str(&format!("  OS: `{os}`\n")),
            (None, None) => {}
        }
        for target in &job.targets {
            out.push_str(&format!("  - `{}` **{}**\n", target.label, target.status));
            if let Some(error) = target.error.as_deref() {
                out.push_str("    ```\n");
                for line in error.lines() {
                    out.push_str("    ");
                    out.push_str(line);
                    out.push('\n');
                }
                out.push_str("    ```\n");
            }
        }
    }
    if !detail.recent_same_check.is_empty() {
        out.push('\n');
        out.push_str("Recent same-check failures on this engine (other PRs or earlier heads):\n");
        for recent in &detail.recent_same_check {
            out.push_str(&format!(
                "- `{}` failed {} time(s) recently. Treat as a flakiness signal, not proof.\n",
                recent.name, recent.prior_failures
            ));
        }
    }
    out.push('\n');
    out.push_str("### Guardrails\n\n");
    out.push_str(
        "- Fix the root cause of the failing check. Do not raise budgets, thresholds or timeouts; \
         do not add retries; do not skip or tag out tests; do not bypass caches.\n\
         - If the failure looks pre-existing on main or flaky rather than caused by this PR, \
         stop and report the evidence. Do not change unrelated code.\n\n",
    );
    if out.len() > MAX_BRIEF_CHARS {
        out.truncate(MAX_BRIEF_CHARS);
        out.push_str("\n…\n");
    }
    Some(out)
}

/// Cheap band-aid detector: a change whose paths and patch only touch
/// timeouts, budgets, test skip/ignore tags, check thresholds, or cache
/// bypass flags. Used when a completion records the revision's diff.
pub fn is_bandaid_change(paths: &[&str], patch: &str) -> bool {
    if paths.is_empty() && patch.trim().is_empty() {
        return false;
    }
    if !patch.trim().is_empty() {
        return patch_looks_like_bandaid(&patch.to_ascii_lowercase());
    }
    paths.iter().all(|path| path_looks_like_budget_or_check(path))
}

fn path_looks_like_budget_or_check(path: &str) -> bool {
    let n = path.to_ascii_lowercase();
    n.ends_with("checks.yaml")
        || n.contains("timeout")
        || n.contains("budget")
        || n.contains("memory")
        || n.contains(".bazelrc")
}

fn patch_looks_like_bandaid(patch_l: &str) -> bool {
    let added: Vec<&str> = patch_l
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .map(|line| line[1..].trim())
        .filter(|line| !line.is_empty())
        .collect();
    if added.is_empty() {
        return false;
    }
    added.iter().all(|line| line_is_bandaid(line))
}

/// A raised limit, skip/ignore tag, or cache-bypass flag — not a mention of
/// `rss()` / `budget()` inside a real fix.
fn line_is_bandaid(line: &str) -> bool {
    let t = line.trim();
    if t.contains("#[ignore")
        || t.contains("#[cfg(not")
        || t.contains("nouse_action_cache")
        || t.contains("remote_accept_cached=false")
        || t.contains("noremote")
        || t.contains("bazel clean")
        || t.contains("disk_cache=")
        || t.contains("xfail")
        || t.contains(".skip(")
        || t.contains("skip =")
        || t.contains("skip=")
    {
        return true;
    }
    assigned_limit_key(t)
}

fn assigned_limit_key(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c != b':' && c != b'=' {
            continue;
        }
        if c == b'=' && bytes.get(i + 1) == Some(&b'=') {
            continue;
        }
        if c == b'=' && i > 0 && bytes[i - 1] == b'=' {
            continue;
        }
        let prefix = lower[..i].trim_end();
        let ident = prefix
            .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .next()
            .unwrap_or("");
        if ident.contains("timeout")
            || ident.contains("budget")
            || ident.contains("rss")
            || ident == "max_lines"
            || ident == "max_files"
        {
            return true;
        }
    }
    false
}

/// Control excerpt: last [`CONTROL_EXCERPT_LINES`] of `full`.
pub fn control_excerpt(full: &str) -> String {
    tail_lines(full, CONTROL_EXCERPT_LINES)
}

/// Count prior failures of each check name from recent `failed_checks` JSON
/// blobs. `current_names` are the names on this attempt, excluded from the
/// count of the current row by the caller omitting it.
pub fn count_recent_same_checks(
    current_names: &[&str],
    recent_failed_checks_json: &[String],
) -> Vec<RecentCheckFailure> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for raw in recent_failed_checks_json {
        let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
            continue;
        };
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            let Some(name) = entry.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            if current_names.contains(&name) && seen.insert(name.to_owned()) {
                *counts.entry(name.to_owned()).or_default() += 1;
            }
        }
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(name, prior_failures)| RecentCheckFailure { name, prior_failures })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_github::{CiProvider, RequiredCheckFailure};

    fn check(name: &str) -> RequiredCheckFailure {
        RequiredCheckFailure {
            job_key: None,
            name: name.into(),
            conclusion: "FAILURE".into(),
            target_url: "https://buildkite.com/org/pipe/builds/9#job-1".into(),
            provider: CiProvider::Buildkite,
            provider_job_id: Some("job-1".into()),
        }
    }

    #[test]
    fn parse_job_reads_agent_os_and_bazel_fail() {
        let log = "\
Runner name: bk-macos-m4-3
Runner OS: macOS
INFO: Running tests
FAIL: //tools/boss/engine/core:core_test (Exit 1)
thread 'rss_gate' panicked at src/lib.rs:10:5:
assertion `left == right` failed
INFO: Elapsed time
";
        let job = parse_job(&check("buildkite/flunge-ci"), log);
        assert_eq!(job.agent.as_deref(), Some("bk-macos-m4-3"));
        assert_eq!(job.os.as_deref(), Some("macos"));
        assert_eq!(job.targets.len(), 1);
        assert_eq!(job.targets[0].label, "//tools/boss/engine/core:core_test");
        assert_eq!(job.targets[0].status, "FAIL");
        assert!(
            job.targets[0].error.as_deref().unwrap_or("").contains("panicked"),
            "{:?}",
            job.targets[0].error
        );
    }

    #[test]
    fn parse_job_classifies_timeout_flaky_and_build_error() {
        let log = "\
TIMEOUT: //foo:slow_test (Timeout)
FLAKY: //foo:flicker
ERROR: //foo:lib: building failed
";
        let job = parse_job(&check("ci"), log);
        let statuses: Vec<_> = job.targets.iter().map(|t| t.status.as_str()).collect();
        assert_eq!(statuses, ["TIMEOUT", "FLAKY", "BUILD_ERROR"]);
    }

    #[test]
    fn format_detailed_brief_none_on_fallback() {
        assert!(format_detailed_brief(&FailureDetail::fallback("log_fetch_failed").to_json()).is_none());
        assert!(format_detailed_brief("not json").is_none());
    }

    #[test]
    fn format_detailed_brief_names_job_target_and_guardrails() {
        let json = FailureDetail {
            ok: true,
            reason: None,
            jobs: vec![JobDetail {
                name: "buildkite/flunge-ci".into(),
                conclusion: "FAILURE".into(),
                url: "https://buildkite.com/x/y/builds/1".into(),
                job_id: Some("job-1".into()),
                provider: "buildkite".into(),
                agent: Some("bk-macos-m4-3".into()),
                os: Some("macos".into()),
                targets: vec![TargetDetail {
                    label: "//foo:bar".into(),
                    status: "FAIL".into(),
                    error: Some("assertion failed".into()),
                }],
            }],
            recent_same_check: vec![RecentCheckFailure {
                name: "buildkite/flunge-ci".into(),
                prior_failures: 2,
            }],
        }
        .to_json();
        let brief = format_detailed_brief(&json).expect("ok snapshot");
        for needle in [
            "buildkite/flunge-ci",
            "https://buildkite.com/x/y/builds/1",
            "bk-macos-m4-3",
            "macos",
            "//foo:bar",
            "**FAIL**",
            "assertion failed",
            "failed 2 time(s) recently",
            "Do not raise budgets",
            "pre-existing",
        ] {
            assert!(brief.contains(needle), "missing {needle}: {brief}");
        }
        for hidden in ["experiment", "treatment", "control arm", "ci_fix_detailed_brief"] {
            assert!(!brief.contains(hidden), "leaked {hidden}: {brief}");
        }
    }

    #[test]
    fn is_bandaid_change_detects_timeout_and_ignore_only_diffs() {
        assert!(is_bandaid_change(
            &["tools/boss/CHECKS.yaml"],
            "--- a/CHECKS.yaml\n+++ b/CHECKS.yaml\n@@\n+max_lines: 4000\n"
        ));
        assert!(is_bandaid_change(
            &["src/lib.rs"],
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+#[ignore]\n"
        ));
        assert!(!is_bandaid_change(
            &["src/lib.rs"],
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+fn fix_the_gate() { assert_eq!(rss(), budget()); }\n"
        ));
        assert!(!is_bandaid_change(&[], ""));
    }

    #[test]
    fn count_recent_same_checks_counts_matching_names() {
        let recent = vec![
            r#"[{"name":"ci/test"}]"#.into(),
            r#"[{"name":"ci/test"},{"name":"ci/lint"}]"#.into(),
            r#"[{"name":"other"}]"#.into(),
        ];
        let counts = count_recent_same_checks(&["ci/test"], &recent);
        assert_eq!(counts.len(), 1);
        assert_eq!(counts[0].name, "ci/test");
        assert_eq!(counts[0].prior_failures, 2);
    }

    #[test]
    fn error_excerpt_is_capped() {
        let mut log = String::from("FAIL: //foo:bar\n");
        for i in 0..80 {
            log.push_str(&format!("line {i:04} {}\n", "x".repeat(80)));
        }
        let job = parse_job(&check("ci"), &log);
        let error = job.targets[0].error.as_deref().unwrap();
        assert!(error.lines().count() <= MAX_ERROR_LINES);
        assert!(error.len() <= MAX_ERROR_CHARS + 8);
    }
}
