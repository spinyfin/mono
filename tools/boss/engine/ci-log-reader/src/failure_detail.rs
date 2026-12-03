//! Parse a failing CI job log into a bounded JSON snapshot the CI-fix
//! revision brief can render, and format that snapshot as markdown.
//!
//! Gathering is best-effort: a fetch or parse miss becomes
//! `{"ok":false,"reason":...}` rather than an error, so minting a revision
//! never blocks on this path.

use boss_github::RequiredCheckFailure;
use serde::{Deserialize, Serialize};

use super::{CiLogReaderFactory, tail_lines};

/// Jobs parsed into one brief. Extra jobs beyond this are omitted.
pub const MAX_JOBS: usize = 4;
/// Maximum targets parsed per job and rendered globally per brief.
pub const MAX_TARGETS: usize = 8;
/// Lines of decisive error kept per target.
pub const MAX_ERROR_LINES: usize = 24;
/// Maximum UTF-8 bytes of decisive error kept per target.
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

/// One failing check/job the engine could name at launch.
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

/// Legacy snapshot field retained for deserialization; never rendered or
/// used to infer flakiness because check-name matches do not identify a failure.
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

/// Result of collecting logs at launch: the first job's full log (for the
/// control 100-line tail) and the JSON snapshot for the treatment brief.
pub struct CollectedFailureDetail {
    pub first_full_log: Option<String>,
    pub json: String,
}

/// Fetch up to [`MAX_JOBS`] failing-job logs. Any incomplete or unparseable
/// gather records a fallback instead of replacing the control brief.
pub async fn collect_failure_detail(
    failures: &[RequiredCheckFailure],
    make_reader: CiLogReaderFactory,
    recent_same_check: Vec<RecentCheckFailure>,
) -> CollectedFailureDetail {
    let mut jobs = Vec::new();
    let mut first_full_log = None;
    let mut reason = (failures.len() > MAX_JOBS).then_some("job_limit_exceeded");
    for (index, failure) in failures.iter().take(MAX_JOBS).enumerate() {
        let Some(job_id) = failure.provider_job_id.as_deref().filter(|id| !id.is_empty()) else {
            reason = Some("no_job_id");
            continue;
        };
        let reader = make_reader(failure.provider, &failure.target_url);
        match reader.read_log_full(job_id).await {
            Ok(log) if !log.is_empty() => {
                if index == 0 {
                    first_full_log = Some(log.clone());
                }
                let mut job = parse_job(failure, &log);
                if let Ok((agent, os)) = reader.read_host(job_id).await {
                    job.agent = agent.or(job.agent);
                    job.os = os.or(job.os);
                }
                if job.targets.is_empty() {
                    reason = Some("no_targets_parsed");
                }
                jobs.push(job);
            }
            _ => reason = Some("partial_fetch_failed"),
        }
    }
    if failures.is_empty() {
        reason = Some("no_job_id");
    }
    let json = FailureDetail {
        ok: reason.is_none(),
        reason: reason.map(str::to_owned),
        jobs,
        recent_same_check,
    }
    .to_json();
    CollectedFailureDetail { first_full_log, json }
}

/// Gather a persisted check snapshot at treated-worker launch; malformed snapshots fall back.
pub async fn collect_snapshot(raw: &str, make_reader: CiLogReaderFactory) -> String {
    let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return FailureDetail::fallback("invalid_checks").to_json();
    };
    let failures: Vec<_> = entries
        .iter()
        .map(|v| {
            let url = v["target_url"].as_str().unwrap_or_default();
            RequiredCheckFailure::builder()
                .name(v["name"].as_str().unwrap_or_default())
                .conclusion(v["conclusion"].as_str().unwrap_or_default())
                .target_url(url)
                .provider(boss_github::provider_for_url(url))
                .maybe_provider_job_id(v["provider_job_id"].as_str().map(str::to_owned))
                .build()
        })
        .collect();
    collect_failure_detail(&failures, make_reader, Vec::new()).await.json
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
        let lower = line.trim().to_ascii_lowercase();
        if agent.is_none()
            && let Some(value) = capture_after(&lower, line.trim(), &["runner name:", "agent:", "running on "])
        {
            agent = Some(trim_token(&value));
        }
        if os.is_none() {
            if let Some(value) = capture_after(&lower, line.trim(), &["runner os:", "operating system:", "os:"]) {
                os = Some(trim_token(&value).to_ascii_lowercase());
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
        if lower.starts_with(key) {
            let idx = 0;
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
        if let Some((status, label)) = target_from_line(line) {
            if let Some((_, _, previous)) = found.iter_mut().find(|(_, existing, _)| existing == &label) {
                if matches!(status.as_str(), "FLAKY" | "TIMEOUT") {
                    *previous = status;
                }
            } else if found.len() < MAX_TARGETS {
                found.push((i, label, status));
            }
        }
    }

    found
        .into_iter()
        .map(|(i, label, status)| TargetDetail {
            error: {
                let start = lines[..i]
                    .iter()
                    .rposition(|line| target_from_line(line).is_some())
                    .map_or(0, |n| n + 1);
                let end = lines[i + 1..]
                    .iter()
                    .position(|line| target_from_line(line).is_some())
                    .map_or(lines.len(), |n| i + 1 + n);
                let diagnostic = (i..end).chain(start..i).find(|&n| decisive(lines[n])).unwrap_or(i);
                excerpt_around(&lines[..end], diagnostic.saturating_sub(2).max(start))
            },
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
            body.push(clip(line, remaining));
            break;
        }
        chars += line.len() + 1;
        body.push((*line).to_owned());
    }
    let text = body.join("\n");
    let text = text.trim();
    if text.is_empty() { None } else { Some(text.to_owned()) }
}

fn decisive(line: &str) -> bool {
    line.contains("panicked at")
        || line.contains("assertion")
        || line.contains("error[")
        || line.starts_with("error:")
        || line.starts_with("ERROR:")
        || line.contains("TIMEOUT")
}

fn clip(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    let mut end = bytes.saturating_sub("…".len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if bytes < "…".len() {
        return String::new();
    }
    format!("{}…", &text[..end])
}

/// Render complete bounded evidence sections, reserving guardrails and the omission notice.
pub fn format_detailed_brief(json: &str) -> Option<String> {
    let detail = FailureDetail::from_json(json)?;
    if !detail.ok {
        return None;
    }
    let mut out = String::from(
        "### Detailed failure\n\n### Guardrails\n\n\
        - Fix the root cause of the failing check. Do not raise budgets, thresholds or timeouts; \
        do not add retries; do not skip or tag out tests; do not bypass caches.\n\
        - If the failure looks pre-existing on main or flaky rather than caused by this PR, \
        stop and report the evidence. Do not change unrelated code.\n\n",
    );
    out.push_str(&format!(
        "Detail gathered for {} of {} checks.\n\n",
        detail.jobs.len(),
        detail.jobs.len()
    ));
    let total: usize = detail.jobs.iter().map(|j| j.targets.len()).sum();
    let mut shown = 0;
    for job in &detail.jobs {
        for target in &job.targets {
            let mut section = format!(
                "- `{}` — {} ({}): {} (job `{}`)\n  host/agent: `{}`; OS: `{}`\n  - `{}` **{}**\n",
                clip(&job.name, 160),
                clip(&job.conclusion, 40),
                clip(&job.provider, 40),
                clip(&job.url, 512),
                clip(job.job_id.as_deref().unwrap_or("unknown"), 100),
                clip(job.agent.as_deref().unwrap_or("unknown"), 100),
                clip(job.os.as_deref().unwrap_or("unknown"), 100),
                clip(&target.label, 256),
                clip(&target.status, 40)
            );
            if let Some(error) = &target.error {
                // Indented code cannot swallow the surrounding prompt, even if the log contains fences.
                section.push('\n');
                for line in clip(error, MAX_ERROR_CHARS).lines() {
                    section.push_str("        ");
                    section.push_str(line);
                    section.push('\n');
                }
                section.push('\n');
            }
            if shown == MAX_TARGETS || out.len() + section.len() + 80 > MAX_BRIEF_CHARS {
                out.push_str(&format!("\n({} more targets omitted)\n", total - shown));
                return Some(out);
            }
            out.push_str(&section);
            shown += 1;
        }
    }
    Some(out)
}

/// Control excerpt: last [`CONTROL_EXCERPT_LINES`] of `full`.
pub fn control_excerpt(full: &str) -> String {
    tail_lines(full, CONTROL_EXCERPT_LINES)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn is_bandaid_change(paths: &[&str], patch: &str) -> bool {
        crate::bandaid::classify_bandaid_change(paths, patch) == crate::bandaid::BandaidDetection::Detected
    }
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
    fn unicode_cuts_and_maximum_brief_preserve_guardrails() {
        let text = format!("{}✓終", "x".repeat(MAX_ERROR_CHARS - 1));
        let excerpt = excerpt_around(&[&text], 0).unwrap();
        assert!(excerpt.len() <= MAX_ERROR_CHARS);
        assert!(excerpt.ends_with('…'));
        let mut job = parse_job(&check("ci"), "FAIL: //foo:bar\nassertion failed");
        job.targets = (0..MAX_TARGETS)
            .map(|n| TargetDetail {
                label: format!("//foo:test{n}"),
                status: "FAIL".into(),
                error: Some("✓".repeat(1500)),
            })
            .collect();
        let detail = FailureDetail {
            ok: true,
            reason: None,
            jobs: vec![job; MAX_JOBS],
            recent_same_check: vec![],
        };
        let brief = format_detailed_brief(&detail.to_json()).unwrap();
        assert!(brief.len() <= MAX_BRIEF_CHARS);
        assert!(brief.contains("Do not raise budgets, thresholds or timeouts"));
        assert!(brief.contains("do not add retries; do not skip or tag out tests; do not bypass caches"));
        assert!(brief.contains("stop and report the evidence"));
        assert!(brief.contains("more targets omitted"));
        assert_eq!(brief.matches("```").count() % 2, 0);
    }

    #[test]
    fn diagnostics_are_found_beyond_preamble_and_before_summary() {
        let log = format!(
            "FAIL: //foo:bar\n{}\nthread 'test' panicked at file.rs:2\nassertion failed\n//foo:bar FLAKY",
            "setup\n".repeat(80)
        );
        let job = parse_job(&check("ci"), &log);
        assert_eq!(job.targets[0].status, "FLAKY");
        assert!(job.targets[0].error.as_ref().unwrap().contains("panicked"));
        let job = parse_job(&check("ci"), "error[E0308]: mismatched types\n//foo:bar FAILED");
        assert!(job.targets[0].error.as_ref().unwrap().contains("error[E0308]"));
        let job = parse_job(&check("ci"), "repos: linux\nuser-agent: bogus\nFAIL: //foo:bar");
        assert_eq!((job.agent, job.os), (None, None));
    }

    #[tokio::test]
    async fn incomplete_gathers_fall_back_without_changing_first_log() {
        fn reader(_: boss_github::CiProvider, url: &str) -> Box<dyn crate::CiLogReader> {
            if url == "missing" {
                crate::noop_reader_for(boss_github::CiProvider::Other, "")
            } else {
                Box::new(crate::FixedContentLogReader::new("FAIL: //foo:bar\nassertion failed"))
            }
        }
        let mut first = check("first");
        first.target_url = "missing".into();
        let result = collect_failure_detail(&[first, check("second")], reader, vec![]).await;
        assert!(result.first_full_log.is_none());
        assert!(result.json.contains("partial_fetch_failed"));
        let mut no_id = check("build-only");
        no_id.provider_job_id = None;
        no_id.target_url = "https://buildkite.com/org/pipe/builds/9".into();
        for checks in [
            vec![check("ci"), no_id.clone()],
            vec![no_id],
            vec![check("ci"); MAX_JOBS + 1],
        ] {
            let detail = collect_failure_detail(&checks, reader, vec![]).await;
            assert!(!FailureDetail::from_json(&detail.json).unwrap().ok);
        }
        fn parse_miss(_: boss_github::CiProvider, _: &str) -> Box<dyn crate::CiLogReader> {
            Box::new(crate::FixedContentLogReader::new("lint failed"))
        }
        assert!(
            collect_failure_detail(&[check("lint")], parse_miss, vec![])
                .await
                .json
                .contains("no_targets_parsed")
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn provider_metadata_uses_structured_host_fields() {
        use crate::CiLogReader;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("provider");
        std::fs::write(&script, r#"#!/bin/sh
case "$2" in
/pipelines/pipe/builds/7) echo '{"jobs":[{"id":"j","agent":{"name":"structured-agent","meta_data":["queue=ci","os=macos"]}}]}' ;;
repos/org/repo/actions/jobs/j) echo '{"runner_name":"structured-runner","labels":["self-hosted","Linux"]}' ;;
*) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bk = crate::BuildkiteLogReader::with_binary(script.to_str().unwrap(), "pipe", "7");
        assert_eq!(
            bk.read_host("j").await.unwrap(),
            (Some("structured-agent".into()), Some("macos".into()))
        );
        let gh = crate::GithubActionsLogReader::with_binary(script.to_str().unwrap()).with_repository("org/repo");
        assert_eq!(
            gh.read_host("j").await.unwrap(),
            (Some("structured-runner".into()), Some("Linux".into()))
        );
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
