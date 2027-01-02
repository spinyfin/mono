//! Parse a failing CI job log into a bounded [`JobDetail`], and define the
//! serde types of the [`FailureDetail`] JSON stored on `ci_remediations` rows.
//!
//! Nothing here fetches logs. Stored snapshots are read back with
//! [`FailureDetail::from_json`].

use std::ops::Range;

use boss_github::RequiredCheckFailure;
use serde::{Deserialize, Serialize};

use super::tail_lines;

/// Failing jobs examined per failure. Extra jobs beyond this are omitted.
pub const MAX_JOBS: usize = 4;
/// Maximum targets parsed per job.
pub const MAX_TARGETS: usize = 8;
/// Lines of decisive error kept per target.
pub const MAX_ERROR_LINES: usize = 24;
/// Maximum UTF-8 bytes of decisive error kept per target.
pub const MAX_ERROR_CHARS: usize = 1500;
/// Trailing log lines stored as the control `log_excerpt`.
pub const CONTROL_EXCERPT_LINES: usize = 100;
/// Failed builds listed by a recent-failure lookup (excluding the current build).
pub const MAX_HISTORY_BUILDS: usize = 5;
/// Failed jobs a recent-failure lookup returns at most.
pub const MAX_HISTORY_LOGS: usize = 5;

/// JSON stored on `ci_remediations.failure_detail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct FailureDetail {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub jobs: Vec<JobDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub recent_same_target: Vec<RecentTargetFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_history: Option<TargetHistoryStatus>,
}

/// One failing check/job the engine could name.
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
    /// Bounded trailing excerpt for non-Bazel jobs or targets without an
    /// associated diagnostic block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
    #[serde(default)]
    #[builder(default)]
    pub context: JobContext,
}

/// Build coordinates and explicit collection failures, retained with the snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobContext {
    pub build_number: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub infrastructure: Option<String>,
    pub fetch_error: Option<String>,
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

/// A prior build where the same Bazel target failed, keyed by label + pipeline/repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentTargetFailure {
    pub label: String,
    pub url: String,
    pub branch: String,
}

/// Outcome of the bounded same-target history lookup.
/// `unavailable` and `none_in_window` must not be read as proof the target is stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetHistoryStatus {
    Found,
    NoneInWindow,
    Unavailable,
}

impl FailureDetail {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"ok":false,"reason":"serialize_failed"}"#.to_owned())
    }

    pub fn from_json(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }
}

fn provider_name(provider: boss_github::CiProvider) -> String {
    match provider {
        boss_github::CiProvider::Buildkite => "buildkite".into(),
        boss_github::CiProvider::GithubActions => "github_actions".into(),
        boss_github::CiProvider::Other => "other".into(),
    }
}

/// Extract unique Bazel test target labels whose status in `log` is a test
/// failure (`FAIL` or `TIMEOUT`), excluding `FLAKY` (passed on retry) and
/// `BUILD_ERROR`.
pub fn extract_failing_test_targets(log: &str) -> Vec<String> {
    let cleaned = super::transient::clean_buildkite_log(log);
    let flaky: std::collections::HashSet<String> = cleaned
        .lines()
        .filter_map(target_from_line)
        .filter(|(status, _)| status == "FLAKY")
        .map(|(_, label)| label)
        .collect();
    let mut labels = Vec::new();
    for (status, label) in cleaned.lines().filter_map(target_from_line) {
        if matches!(status.as_str(), "FAIL" | "TIMEOUT") && !flaky.contains(&label) && !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

/// Extract unique failing test target labels (`FAIL` or `TIMEOUT`, excluding
/// `FLAKY` and `BUILD_ERROR`) from a parsed [`JobDetail`].
pub fn failing_test_targets_from_job(job: &JobDetail) -> Vec<String> {
    let mut labels = Vec::new();
    for target in &job.targets {
        if matches!(target.status.as_str(), "FAIL" | "TIMEOUT") && !labels.contains(&target.label) {
            labels.push(target.label.clone());
        }
    }
    labels
}

/// Extract unique failing test target labels (`FAIL` or `TIMEOUT`, excluding
/// `FLAKY` and `BUILD_ERROR`) from a stored [`FailureDetail`] JSON payload.
pub fn failing_test_targets_from_detail(raw: &str) -> Vec<(String, String)> {
    let Some(detail) = FailureDetail::from_json(raw) else {
        return Vec::new();
    };
    if !detail.ok {
        return Vec::new();
    }
    let mut out = Vec::new();
    for job in &detail.jobs {
        for label in failing_test_targets_from_job(job) {
            let entry = (label, job.url.clone());
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
    }
    out
}

/// Parse one job log into a [`JobDetail`]. Public for unit tests.
pub fn parse_job(failure: &RequiredCheckFailure, log: &str) -> JobDetail {
    let cleaned = super::transient::clean_buildkite_log(log);
    parse_job_cleaned(failure, &cleaned)
}

fn parse_job_cleaned(failure: &RequiredCheckFailure, log: &str) -> JobDetail {
    let (agent, os) = parse_agent_os(log);
    let (targets, reported_output) = parse_targets(log);
    let log_tail = if targets.is_empty() || targets.iter().any(|target| target.error.is_none()) {
        job_tail(log, &targets, &reported_output)
    } else {
        None
    };
    JobDetail {
        name: failure.name.clone(),
        conclusion: failure.conclusion.clone(),
        url: failure.target_url.clone(),
        job_id: failure.provider_job_id.clone(),
        provider: provider_name(failure.provider),
        agent,
        os,
        targets,
        log_tail,
        context: JobContext {
            build_number: super::parse_buildkite_build_id(&failure.target_url),
            infrastructure: (!log.is_empty()).then(|| infrastructure(log)).flatten(),
            ..Default::default()
        },
    }
}

/// Excerpt shown for the job's targets that have no error of their own.
/// `reported_output` holds the test.log blocks already quoted by other targets;
/// they are left out so they cannot displace, say, a compile error.
fn job_tail(log: &str, targets: &[TargetDetail], reported_output: &[Range<usize>]) -> Option<String> {
    if targets.iter().all(|target| target.error.is_none()) {
        let lines: Vec<&str> = log.lines().collect();
        return failing_tests(&lines)
            .or_else(|| first_error_excerpt(log))
            .or_else(|| capped_tail(log));
    }
    let rest = without_reported_output(log, reported_output);
    first_error_excerpt(&rest).or_else(|| capped_tail(&rest))
}

fn without_reported_output(log: &str, reported_output: &[Range<usize>]) -> String {
    log.lines()
        .enumerate()
        .filter(|(n, _)| !reported_output.iter().any(|block| block.contains(n)))
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn infrastructure(log: &str) -> Option<String> {
    let evidence = super::transient::JobEvidence {
        state: "failed".to_owned(),
        exit_status: None,
        signal_reason: None,
        log_tail: Some(log.to_owned()),
    };
    match super::transient::classify_job(&evidence) {
        super::transient::Verdict::Transient {
            signal,
            summary,
            evidence,
        } => Some(format!("{}: {summary} ({evidence})", signal.as_str())),
        _ => None,
    }
}

/// Diagnostics of the targets in `log` that failed to build, joined. Bounded by
/// the per-target excerpt size, so it is safe to append to a brief.
pub(crate) fn build_error_excerpt(log: &str) -> Option<String> {
    let (targets, reported_output) = parse_targets(log);
    let mut errors: Vec<String> = targets
        .into_iter()
        .filter(|target| target.status == "BUILD_ERROR")
        .filter_map(|target| target.error.map(|error| format!("{}:\n{error}", target.label)))
        .take(3)
        .collect();
    // Compiler output need not name a target. Keep a bounded diagnostic
    // outside quoted test logs even when the summary could not own it.
    if let Some(error) = first_error_excerpt(&without_reported_output(log, &reported_output)) {
        errors.push(error);
    }
    (!errors.is_empty()).then(|| errors.join("\n"))
}

fn first_error_excerpt(log: &str) -> Option<String> {
    let lines: Vec<_> = log.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.starts_with("ERROR:") || decisive(line) || line.contains("rustc-LLVM ERROR:"))?;
    excerpt_around(&lines, start.saturating_sub(2))
}

fn capped_tail(log: &str) -> Option<String> {
    let tail = tail_lines(log, MAX_ERROR_LINES);
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(clip_suffix(trimmed, MAX_ERROR_CHARS))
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
        if os.is_none()
            && let Some(value) = capture_after(&lower, line.trim(), &["runner os:", "operating system:", "os:"])
        {
            os = Some(trim_token(&value).to_ascii_lowercase());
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
            let rest = original.get(key.len()..)?.trim();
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

/// Failed targets named in the log, plus the line ranges of the test.log
/// blocks belonging to targets that got an error.
fn parse_targets(log: &str) -> (Vec<TargetDetail>, Vec<Range<usize>>) {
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

    // Output blocks and final summaries need not occur in the same order.
    // Only a named block (or a single-target log) can establish ownership.
    let blocks: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let trimmed = line.trim();
            let header = trimmed.contains("Test output for ")
                || ["FAIL:", "FAILED:", "TIMEOUT:", "FLAKY:", "ERROR:"]
                    .iter()
                    .any(|prefix| trimmed.starts_with(prefix));
            header
                .then(|| first_bazel_label(trimmed))
                .flatten()
                .map(|label| (i, label))
        })
        .collect();
    let single_target = found.len() == 1;
    let mut reported_output = Vec::new();
    let targets = found
        .into_iter()
        .map(|(_, label, status)| {
            // (header line, end of its output, whether it is a test.log block)
            let owned: Vec<(usize, usize, bool)> = blocks
                .iter()
                .enumerate()
                .filter(|(_, (_, owner))| owner == &label)
                .map(|(block, (start, _))| {
                    let end = blocks.get(block + 1).map_or(lines.len(), |(n, _)| *n);
                    if !lines[*start].contains("Test output for ") {
                        return (*start, end, false);
                    }
                    let end = (*start + 1..end)
                        .find(|&n| lines[n].starts_with("===================="))
                        .unwrap_or(end);
                    (*start, end, true)
                })
                .collect();
            // Failing test cases from every shard or attempt of this target.
            let test_output: Vec<&str> = owned
                .iter()
                .filter(|(_, _, is_test)| *is_test)
                .flat_map(|&(start, end, _)| lines[start..end].iter().copied())
                .collect();
            let error = failing_tests(&test_output)
                .or_else(|| {
                    owned.iter().find_map(|&(start, end, is_test)| {
                        if is_test {
                            test_log_excerpt(&lines, start, end)
                        } else {
                            diagnostic_excerpt(&lines, start, end)
                        }
                    })
                })
                .or_else(|| {
                    (single_target && blocks.is_empty())
                        .then(|| failing_tests(&lines).or_else(|| diagnostic_excerpt(&lines, 0, lines.len())))
                        .flatten()
                });
            if error.is_some() {
                reported_output.extend(
                    owned
                        .iter()
                        .filter(|(_, _, is_test)| *is_test)
                        .map(|&(start, end, _)| start..end),
                );
            }
            TargetDetail { label, status, error }
        })
        .collect();
    (targets, reported_output)
}

fn failing_tests(lines: &[&str]) -> Option<String> {
    super::test_failures::select_failing_tests(lines, MAX_ERROR_LINES, MAX_ERROR_CHARS)
}

fn test_log_excerpt(lines: &[&str], start: usize, end: usize) -> Option<String> {
    let first = diagnostic_excerpt(lines, start, end);
    if end - start <= MAX_ERROR_LINES {
        return first.or_else(|| excerpt_around(&lines[..end], start));
    }
    // Preserve the test.log failure summary as well as the first assertion.
    let tail = lines[end.saturating_sub(8).max(start)..end].join("\n");
    Some(format!(
        "{}\n… test output tail …\n{}",
        clip(first.as_deref().unwrap_or(lines[start]), 900),
        clip_suffix(&tail, 500)
    ))
}

fn diagnostic_excerpt(lines: &[&str], start: usize, end: usize) -> Option<String> {
    let diagnostic = (start..end)
        .find(|&n| decisive(lines[n]))
        .or_else(|| (start..end).find(|&n| lines[n].starts_with("ERROR:")))?;
    excerpt_around(&lines[..end], diagnostic.saturating_sub(2).max(start))
}

pub(crate) fn target_from_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    for (prefix, status) in [
        ("FAIL:", "FAIL"),
        ("FAILED:", "FAIL"),
        ("TIMEOUT:", "TIMEOUT"),
        ("FLAKY:", "FLAKY"),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if rest.starts_with("//")
                && let Some(label) = first_bazel_label(rest).filter(|label| rest.starts_with(label))
            {
                return Some((status.to_owned(), label));
            }
        }
    }
    if let Some(rest) = trimmed.strip_prefix("ERROR:")
        && let Some(label) = first_bazel_label(rest)
    {
        return Some(("BUILD_ERROR".to_owned(), label));
    }
    if trimmed.starts_with("//")
        && let Some(label) = first_bazel_label(trimmed).filter(|label| trimmed.starts_with(label))
    {
        let rest = trimmed[label.len()..].trim_start();
        let rest = rest.strip_prefix("(cached)").map_or(rest, str::trim_start);
        if has_status_token(rest, "TIMEOUT") {
            return Some(("TIMEOUT".into(), label));
        }
        if has_status_token(rest, "FLAKY") {
            return Some(("FLAKY".into(), label));
        }
        if has_status_token(rest, "FAILED") {
            return Some(("FAIL".into(), label));
        }
    }
    None
}

fn has_status_token(rest: &str, token: &str) -> bool {
    rest.strip_prefix(token)
        .is_some_and(|after| after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == ',' || c == '('))
}

fn first_bazel_label(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut offset = 0;
    while let Some(rel) = s[offset..].find("//") {
        let start = offset + rel;
        let valid_boundary = start == 0
            || matches!(
                bytes[start - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'(' | b'\'' | b'"' | b'`'
            );
        if valid_boundary {
            let rest = &s[start..];
            let label: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '_' | '.' | '-' | '+'))
                .collect();
            let trimmed = label.trim_end_matches(':');
            if let Some((_, target)) = trimmed.split_once(':')
                && !target.is_empty()
            {
                return Some(trimmed.to_owned());
            }
        }
        offset = start + 2;
    }
    None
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
    line.contains("panicked at") || line.contains("assertion") || line.contains("error[") || line.starts_with("error:")
}

pub(crate) fn clip(text: &str, bytes: usize) -> String {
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

fn clip_suffix(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    if bytes < "…".len() {
        return String::new();
    }
    let mut start = text.len().saturating_sub(bytes.saturating_sub("…".len()));
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

/// Control excerpt: last [`CONTROL_EXCERPT_LINES`] of `full`.
pub fn control_excerpt(full: &str) -> String {
    tail_lines(full, CONTROL_EXCERPT_LINES)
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
    fn failing_test_targets_exclude_flaky_and_build_error() {
        let log = "\
FAIL: //foo:real_fail (Exit 1)
TIMEOUT: //foo:slow_test (Timeout)
FLAKY: //foo:flicker
ERROR: //foo:lib: building failed
";
        assert_eq!(
            extract_failing_test_targets(log),
            vec!["//foo:real_fail", "//foo:slow_test"]
        );
        let job = parse_job(&check("ci"), log);
        assert_eq!(
            failing_test_targets_from_job(&job),
            vec!["//foo:real_fail", "//foo:slow_test"]
        );
        let detail = FailureDetail::builder().ok(true).jobs(vec![job]).build();
        let pairs = failing_test_targets_from_detail(&detail.to_json());
        assert_eq!(
            pairs.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
            vec!["//foo:real_fail", "//foo:slow_test"]
        );
        // A FLAKY-only log yields no failing test targets.
        let flaky_only = "FLAKY: //foo:flicker\n";
        assert!(extract_failing_test_targets(flaky_only).is_empty());
        let flaky_job = parse_job(&check("ci"), flaky_only);
        assert!(failing_test_targets_from_job(&flaky_job).is_empty());
        let flaky_detail = FailureDetail::builder().ok(true).jobs(vec![flaky_job]).build();
        assert!(failing_test_targets_from_detail(&flaky_detail.to_json()).is_empty());
    }

    #[test]
    fn unicode_cuts_respect_the_error_cap() {
        let text = format!("{}✓終", "x".repeat(MAX_ERROR_CHARS - 1));
        let excerpt = excerpt_around(&[&text], 0).unwrap();
        assert!(excerpt.len() <= MAX_ERROR_CHARS);
        assert!(excerpt.ends_with('…'));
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

    #[test]
    fn non_bazel_and_unassociated_jobs_keep_a_log_tail() {
        let lint = parse_job(
            &check("buildkite/lint"),
            "Runner name: bk-lint-1\nRunner OS: linux\ncheckleft: line too long\n",
        );
        assert!(lint.targets.is_empty());
        assert_eq!(lint.agent.as_deref(), Some("bk-lint-1"));
        assert!(
            lint.log_tail
                .as_deref()
                .is_some_and(|t| t.contains("checkleft: line too long"))
        );

        let ambiguous = parse_job(
            &check("buildkite/ambiguous"),
            "thread 'b' panicked at b.rs:1\n//foo:a FAILED in 1.2s\n//foo:b FAILED in 2.3s\n",
        );
        let labels: Vec<_> = ambiguous.targets.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["//foo:a", "//foo:b"]);
        assert!(ambiguous.log_tail.unwrap().contains("panicked at b.rs:1"));
    }

    #[test]
    fn target_parser_anchors_to_bazel_shapes_and_ignores_urls_and_prose() {
        let log = "\
INFO: Connecting to http://localhost:8080/health FAILED with 503
ERROR: request to https://api.example.com:8443/v1 failed
Note: see //docs/guide:readme because the previous step FAILED
FAIL: //pkg:unit_test (Exit 1)
TIMEOUT: //pkg:slow_test (Timeout)
//pkg:cached_test (cached) FAILED in 1.2s
//pkg:flaky_test  FLAKY, failed in 1 out of 3 in 2.1s
";
        let (targets, _) = parse_targets(log);
        let found: Vec<(&str, &str)> = targets.iter().map(|t| (t.label.as_str(), t.status.as_str())).collect();
        assert_eq!(
            found,
            vec![
                ("//pkg:unit_test", "FAIL"),
                ("//pkg:slow_test", "TIMEOUT"),
                ("//pkg:cached_test", "FAIL"),
                ("//pkg:flaky_test", "FLAKY"),
            ]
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
/pipelines/pipe/builds/7) mkdir "$(dirname "$0")/fetched" || exit 1; echo '{"web_url":"https://buildkite.com/org/pipe/builds/7","number":7,"jobs":[{"type":"script","id":"j","name":"Bazel tests","started_at":"2026-12-06T10:00:00Z","finished_at":"2026-12-06T10:01:00Z","agent":{"name":"structured-agent","hostname":"ci-host","meta_data":["queue=ci","os=macos"]}}]}' ;;
repos/org/repo/actions/jobs/j) echo '{"runner_name":"structured-runner","labels":["self-hosted","Linux"]}' ;;
*) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bk = crate::reader_for_with_binaries(
            CiProvider::Buildkite,
            "https://buildkite.com/org/pipe/builds/7#j",
            script.to_str().unwrap(),
            "unused",
        );
        assert_eq!(
            bk.read_host("j").await.unwrap(),
            (Some("ci-host".into()), Some("macos".into()))
        );
        // A second provider fetch would fail: both lookups must share the build.
        assert_eq!(bk.read_host("j").await.unwrap().0.as_deref(), Some("ci-host"));
        let record = bk.read_build_record().await.unwrap().unwrap();
        assert_eq!(record.number, 7);
        let job = record.job("j").unwrap();
        assert_eq!(job.started_at.as_deref(), Some("2026-12-06T10:00:00Z"));
        assert_eq!(job.finished_at.as_deref(), Some("2026-12-06T10:01:00Z"));
        assert!(
            crate::parse_validated_buildkite_build(
                r#"{"web_url":"https://buildkite.com/other/pipe/builds/7","jobs":[]}"#,
                "https://buildkite.com/org/pipe/builds/7",
            )
            .is_err()
        );
        let gh = crate::GithubActionsLogReader::with_binary(script.to_str().unwrap()).with_repository("org/repo");
        assert_eq!(
            gh.read_host("j").await.unwrap(),
            (Some("structured-runner".into()), Some("Linux".into()))
        );
    }

    #[test]
    fn unicode_comment_with_later_label_is_not_a_summary() {
        for log in [
            "// 😀 //a:b FAILED",
            "// comment //a:b FAILED",
            "FAIL: // 😀 //a:b FAILED",
        ] {
            assert!(parse_job(&check("ci"), log).targets.is_empty(), "{log}");
        }
    }

    #[test]
    fn raw_buildkite_log_is_cleaned_before_parsing() {
        let log = "\x1b_bk;t=123\x07\x1b[32mAgent: build-agent\x1b[0m\n\x1b_bk;t=124\x07\x1b[31mFAIL: //pkg:first\x1b[0m\n\x1b_bk;t=125\x07//pkg:second FAILED in 1s\n";
        let job = parse_job(&check("ci"), log);
        assert_eq!(job.agent.as_deref(), Some("build-agent"));
        assert_eq!(
            job.targets.iter().map(|t| t.label.as_str()).collect::<Vec<_>>(),
            vec!["//pkg:first", "//pkg:second"]
        );
        let tail = job.log_tail.unwrap();
        assert!(tail.contains("//pkg:second FAILED"));
        assert!(!tail.contains('\x1b'));
        assert!(!tail.contains('\x07'));
    }

    #[test]
    fn summaries_use_named_output_blocks_instead_of_summary_order() {
        let log = "Test output for //foo:b:\nthread 'b' panicked at b.rs:1\nassertion b failed\nTest output for //foo:a:\nthread 'a' panicked at a.rs:1\nassertion a failed\n//foo:a FAILED\n//foo:b FAILED";
        let (targets, _) = parse_targets(log);
        assert_eq!(targets.len(), 2);
        assert!(targets[0].error.as_deref().unwrap().contains("a.rs:1"));
        assert!(!targets[0].error.as_deref().unwrap().contains("b.rs:1"));
        assert!(targets[1].error.as_deref().unwrap().contains("b.rs:1"));
    }

    #[test]
    fn compiler_diagnostic_wins_over_generic_action_header() {
        let log = format!(
            "ERROR: /repo/BUILD.bazel:1:1: compiling //foo:lib failed\n{}error[E0308]: mismatched types",
            "preamble\n".repeat(40)
        );
        assert!(
            parse_targets(&log).0[0]
                .error
                .as_deref()
                .unwrap()
                .contains("error[E0308]")
        );
        let ambiguous = parse_targets("thread 'b' panicked at b.rs:1\n//foo:a FAILED\n//foo:b FAILED").0;
        assert!(ambiguous.iter().all(|target| target.error.is_none()));
    }

    #[test]
    fn error_excerpt_is_capped() {
        let mut log = String::from("FAIL: //foo:bar\nerror[E0308]: mismatched types\n");
        for i in 0..80 {
            log.push_str(&format!("line {i:04} {}\n", "x".repeat(80)));
        }
        let job = parse_job(&check("ci"), &log);
        let error = job.targets[0].error.as_deref().unwrap();
        assert!(error.lines().count() <= MAX_ERROR_LINES);
        assert!(error.len() <= MAX_ERROR_CHARS + 8);
    }
}

#[cfg(test)]
#[path = "failure_detail_evidence_tests.rs"]
mod evidence_tests;

#[cfg(test)]
mod retry_target_tests {
    #[test]
    fn fail_then_flaky_is_not_a_failure() {
        assert!(
            super::extract_failing_test_targets("FAIL: //x:test (Exit 1)\n//x:test FLAKY, failed in 1 out of 2")
                .is_empty()
        );
        assert_eq!(
            super::extract_failing_test_targets("FAIL: //x:test (Exit 1)\n//y:test TIMEOUT"),
            vec!["//x:test", "//y:test"]
        );
    }
}
