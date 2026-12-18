//! Parse a failing CI job log into a bounded JSON snapshot the CI-fix
//! revision brief can render, and format that snapshot as markdown.
//!
//! Gathering is best-effort: a fetch or parse miss becomes
//! `{"ok":false,"reason":...}` rather than an error, so minting a revision
//! never blocks on this path.

use std::ops::Range;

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
/// Failed builds inspected for a same-target match (excluding the current build).
pub const MAX_HISTORY_BUILDS: usize = 5;
/// Prior job logs fetched while matching target labels.
pub const MAX_HISTORY_LOGS: usize = 5;
/// Prior matches rendered in the brief.
pub const MAX_RENDERED_HISTORY: usize = 3;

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
    pub fn fallback(reason: &str) -> Self {
        Self {
            ok: false,
            reason: Some(reason.to_owned()),
            jobs: Vec::new(),
            recent_same_target: Vec::new(),
            target_history: Some(TargetHistoryStatus::Unavailable),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"ok":false,"reason":"serialize_failed"}"#.to_owned())
    }

    pub fn from_json(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }

    /// True when at least one job carries usable failure evidence (a target
    /// error excerpt or a non-empty job log tail). Empty fallbacks and
    /// all-fetch-failed snapshots return `false` so callers do not suppress a
    /// stored control `log_excerpt`.
    pub fn has_usable_evidence(&self) -> bool {
        self.jobs.iter().any(|job| {
            job.targets
                .iter()
                .any(|target| target.error.as_deref().is_some_and(|e| !e.trim().is_empty()))
                || job.log_tail.as_deref().is_some_and(|t| !t.trim().is_empty())
        })
    }

    /// True when at least one job in this snapshot names a failing Bazel target.
    pub fn has_bazel_targets(&self) -> bool {
        self.jobs.iter().any(|job| !job.targets.is_empty())
    }
}

/// Bounded sub-timeout for the optional same-target history scan so a slow
/// history lookup never consumes the full gather budget or discards collected
/// jobs.
const TARGET_HISTORY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Result of collecting logs at mint: the first job's full log (for the
/// control 100-line tail) and the JSON snapshot for the treatment brief.
pub struct CollectedFailureDetail {
    pub first_full_log: Option<String>,
    pub json: String,
}

/// Fetch up to [`MAX_JOBS`] failing-job logs. Log fetch failures, missing job
/// ids, or exceeding [`MAX_JOBS`] record an explicit incomplete-collection notice.
/// Per-job metadata misses, non-Bazel jobs, and unassociated diagnostics degrade
/// gracefully within the job.
pub async fn collect_failure_detail(
    failures: &[RequiredCheckFailure],
    make_reader: CiLogReaderFactory,
) -> CollectedFailureDetail {
    let first_log = std::sync::Mutex::new(None);
    let partial_jobs = std::sync::Mutex::new(Vec::new());
    let json = collect_failure_detail_with_sink(failures, make_reader, &first_log, Some(&partial_jobs)).await;
    CollectedFailureDetail {
        first_full_log: first_log.into_inner().ok().flatten(),
        json,
    }
}

async fn collect_failure_detail_with_sink(
    failures: &[RequiredCheckFailure],
    make_reader: CiLogReaderFactory,
    first_log_out: &std::sync::Mutex<Option<String>>,
    partial_jobs_out: Option<&std::sync::Mutex<Vec<JobDetail>>>,
) -> String {
    let mut jobs = Vec::new();
    let mut readers = std::collections::HashMap::new();
    let mut first_with_job_seen = false;
    let mut reason = (failures.len() > MAX_JOBS).then_some("job_limit_exceeded");
    for failure in failures.iter().take(MAX_JOBS) {
        let Some(job_id) = failure.provider_job_id.as_deref().filter(|id| !id.is_empty()) else {
            reason = Some("no_job_id");
            let mut job = parse_job_cleaned(failure, "");
            job.context.fetch_error = Some("failing check has no provider job id".into());
            if let Some(sink) = partial_jobs_out
                && let Ok(mut guard) = sink.lock()
            {
                guard.push(job.clone());
            }
            jobs.push(job);
            continue;
        };
        let is_first_with_job = !first_with_job_seen;
        first_with_job_seen = true;
        let key = if failure.provider == boss_github::CiProvider::Buildkite {
            failure.target_url.split('#').next().unwrap_or(&failure.target_url)
        } else {
            &failure.target_url
        };
        let reader = readers
            .entry(key.to_owned())
            .or_insert_with(|| make_reader(failure.provider, &failure.target_url));
        let (mut job, cleaned_log) = match reader.read_log_full(job_id).await {
            Ok(log) if !log.is_empty() => {
                if is_first_with_job && let Ok(mut guard) = first_log_out.lock() {
                    *guard = Some(log.clone());
                }
                let cleaned = super::transient::clean_buildkite_log(&log);
                let job = parse_job_cleaned(failure, &cleaned);
                (job, Some(cleaned))
            }
            result => {
                reason = Some("partial_fetch_failed");
                let mut job = parse_job_cleaned(failure, "");
                job.context.fetch_error = Some(match result {
                    Err(err) => clip(&format!("{err:#}"), MAX_ERROR_CHARS),
                    Ok(_) => "provider returned an empty log".into(),
                });
                (job, None)
            }
        };
        if let Ok((agent, os)) = reader.read_host(job_id).await {
            job.agent = agent.or(job.agent);
            job.os = os.or(job.os);
        }
        if let Ok(Some(build)) = reader.read_build_record().await
            && let Some(record) = build.job(job_id)
        {
            job.name = record.name.clone().unwrap_or(job.name);
            job.agent = job.agent.or_else(|| record.agent_name.clone());
            job.context.started_at = record.started_at.clone();
            job.context.finished_at = record.finished_at.clone();
            job.context.infrastructure = infrastructure(cleaned_log.as_deref(), Some(&record.outcome));
        }
        if let Some(sink) = partial_jobs_out
            && let Ok(mut guard) = sink.lock()
        {
            guard.push(job.clone());
        }
        jobs.push(job);
    }
    if failures.is_empty() {
        reason = Some("no_job_id");
    }
    let (recent_same_target, target_history) =
        match tokio::time::timeout(TARGET_HISTORY_TIMEOUT, collect_target_history(&jobs, make_reader)).await {
            Ok(result) => result,
            Err(_) => (Vec::new(), TargetHistoryStatus::Unavailable),
        };
    FailureDetail {
        ok: reason.is_none(),
        reason: reason.map(str::to_owned),
        jobs,
        recent_same_target,
        target_history: Some(target_history),
    }
    .to_json()
}

/// Gather a persisted check snapshot at revision mint; malformed snapshots fall back.
/// The first fetched full log is recorded into `first_log_out`
/// immediately so a later timeout still retains the control log tail.
/// Each collected job is also appended to `partial_jobs_out` so an outer
/// gather timeout can keep already-collected job evidence.
pub async fn collect_snapshot(
    raw: &str,
    make_reader: CiLogReaderFactory,
    first_log_out: &std::sync::Mutex<Option<String>>,
    partial_jobs_out: Option<&std::sync::Mutex<Vec<JobDetail>>>,
) -> String {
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
    collect_failure_detail_with_sink(&failures, make_reader, first_log_out, partial_jobs_out).await
}

async fn collect_target_history(
    jobs: &[JobDetail],
    make_reader: CiLogReaderFactory,
) -> (Vec<RecentTargetFailure>, TargetHistoryStatus) {
    let labels: std::collections::BTreeSet<&str> = jobs
        .iter()
        .flat_map(|job| job.targets.iter().map(|target| target.label.as_str()))
        .collect();
    if labels.is_empty() {
        return (Vec::new(), TargetHistoryStatus::Unavailable);
    }
    let current_job_ids: std::collections::BTreeSet<&str> =
        jobs.iter().filter_map(|job| job.job_id.as_deref()).collect();
    let current_builds: std::collections::BTreeSet<&str> = jobs
        .iter()
        .map(|job| job.url.split('#').next().unwrap_or(&job.url))
        .collect();
    let mut found = Vec::new();
    let mut inspected = 0usize;
    let mut listed_empty = false;
    let mut logs_fetched = 0usize;
    let mut seen_keys = std::collections::HashSet::new();
    for job in jobs {
        let provider = match job.provider.as_str() {
            "buildkite" => boss_github::CiProvider::Buildkite,
            "github_actions" => boss_github::CiProvider::GithubActions,
            _ => continue,
        };
        let pipeline_key = job.url.split('#').next().unwrap_or(&job.url);
        if !seen_keys.insert(pipeline_key.to_owned()) {
            continue;
        }
        let reader = make_reader(provider, &job.url);
        let priors = match reader.list_recent_failed_jobs().await {
            Ok(priors) if priors.is_empty() => {
                listed_empty = true;
                continue;
            }
            Ok(priors) => priors,
            Err(_) => continue,
        };
        for prior in priors.into_iter().take(MAX_HISTORY_BUILDS) {
            let prior_build = prior.url.split('#').next().unwrap_or(&prior.url);
            if current_builds.contains(prior_build) || current_job_ids.contains(prior.job_id.as_str()) {
                continue;
            }
            if logs_fetched >= MAX_HISTORY_LOGS {
                break;
            }
            logs_fetched += 1;
            let Ok(log) = make_reader(provider, &prior.url).read_log_full(&prior.job_id).await else {
                continue;
            };
            inspected += 1;
            for target in parse_targets(&super::transient::clean_buildkite_log(&log)).0 {
                if labels.contains(target.label.as_str())
                    && !found
                        .iter()
                        .any(|hit: &RecentTargetFailure| hit.label == target.label && hit.url == prior.url)
                {
                    found.push(RecentTargetFailure {
                        label: target.label,
                        url: prior.url.clone(),
                        branch: prior.branch.clone(),
                    });
                }
            }
        }
    }
    if !found.is_empty() {
        found.truncate(MAX_RENDERED_HISTORY);
        (found, TargetHistoryStatus::Found)
    } else if inspected > 0 || listed_empty {
        (Vec::new(), TargetHistoryStatus::NoneInWindow)
    } else {
        (Vec::new(), TargetHistoryStatus::Unavailable)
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
            infrastructure: (!log.is_empty()).then(|| infrastructure(Some(log), None)).flatten(),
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

fn infrastructure(log: Option<&str>, outcome: Option<&super::JobOutcome>) -> Option<String> {
    let evidence = super::transient::JobEvidence {
        state: outcome.map_or("failed", |o| o.state.as_str()).to_owned(),
        exit_status: outcome.and_then(|o| o.exit_status),
        signal_reason: outcome.and_then(|o| o.signal_reason.clone()),
        log_tail: log.map(str::to_owned),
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

fn append_indented_block(section: &mut String, text: &str) {
    // Indented code cannot swallow the surrounding prompt, even if the log contains fences.
    section.push('\n');
    for line in clip(text, MAX_ERROR_CHARS).lines() {
        section.push_str("        ");
        section.push_str(line);
        section.push('\n');
    }
    section.push('\n');
}

/// Render complete bounded evidence sections, reserving guardrails and the omission notice.
pub fn format_detailed_brief(json: &str) -> Option<String> {
    let detail = FailureDetail::from_json(json)?;
    Some(format_detailed_brief_from_detail(&detail))
}

/// Render a parsed [`FailureDetail`] snapshot as markdown.
pub fn format_detailed_brief_from_detail(detail: &FailureDetail) -> String {
    let mut out = String::from(
        "### Detailed failure\n\n#### Guardrails\n\n\
        - Reproduce only the failing targets named below, using the narrowest set. Do not run full Bazel or Clippy sweeps. \
        When a failing job has no Bazel target (for example a lint, frontend, or contract job), run that job's own verification command instead of an unrelated sweep. \
        If job evidence is missing, obtain it before attempting a local reproduction.\n\
        - Fix the root cause of the failing check. Do not raise budgets, thresholds or timeouts; \
        do not add retries; do not skip or tag out tests; do not bypass caches.\n\
        - If the failure looks pre-existing on main or flaky rather than caused by this PR, \
        stop and report the evidence. Do not change unrelated code.\n\n",
    );
    if !detail.ok {
        out.push_str(&format!(
            "CI log collection incomplete: {}.\n\n",
            clip(detail.reason.as_deref().unwrap_or("unknown collection failure"), 300)
        ));
    }
    out.push_str(&format_target_history(detail));
    let total: usize = detail.jobs.iter().map(|j| j.targets.len().max(1)).sum();
    let mut shown = 0;
    for job in &detail.jobs {
        let mut header = format!(
            "- `{}` — {} ({}): {} (job `{}`)\n  host/agent: `{}`; OS: `{}`\n",
            clip(&job.name, 160),
            clip(&job.conclusion, 40),
            clip(&job.provider, 40),
            clip(&job.url, 512),
            clip(job.job_id.as_deref().unwrap_or("unknown"), 100),
            clip(job.agent.as_deref().unwrap_or("unknown"), 100),
            clip(job.os.as_deref().unwrap_or("unknown"), 100),
        );
        header.push_str(&format!(
            "  build: `{}`; started: `{}`; finished: `{}`\n",
            clip(job.context.build_number.as_deref().unwrap_or("unknown"), 40),
            clip(job.context.started_at.as_deref().unwrap_or("unavailable"), 60),
            clip(job.context.finished_at.as_deref().unwrap_or("unavailable"), 60),
        ));
        if let Some(classification) = &job.context.infrastructure {
            header.push_str("  Infrastructure classification (do not reproduce locally):\n");
            append_indented_block(&mut header, classification);
        }
        if let Some(reason) = &job.context.fetch_error {
            header.push_str("  CI job log could not be fetched:\n");
            append_indented_block(&mut header, reason);
        }
        if job.targets.is_empty() {
            let mut section = header;
            if let Some(tail) = &job.log_tail {
                append_indented_block(&mut section, tail);
            }
            if shown == MAX_TARGETS || out.len() + section.len() + 80 > MAX_BRIEF_CHARS {
                out.push_str(&format!("\n({} more targets omitted)\n", total - shown));
                return out;
            }
            out.push_str(&section);
            shown += 1;
            continue;
        }
        let mut emitted_job_tail = false;
        for target in &job.targets {
            let mut section = format!(
                "{header}  - `{}` **{}**\n",
                clip(&target.label, 256),
                clip(&target.status, 40)
            );
            if let Some(error) = &target.error {
                append_indented_block(&mut section, error);
            } else if !emitted_job_tail && let Some(tail) = &job.log_tail {
                append_indented_block(&mut section, tail);
                emitted_job_tail = true;
            }
            if shown == MAX_TARGETS || out.len() + section.len() + 80 > MAX_BRIEF_CHARS {
                out.push_str(&format!("\n({} more targets omitted)\n", total - shown));
                return out;
            }
            out.push_str(&section);
            shown += 1;
        }
    }
    out
}

fn format_target_history(detail: &FailureDetail) -> String {
    let mut out = String::from("#### Recent same-target failures\n\n");
    match detail.target_history.unwrap_or(TargetHistoryStatus::Unavailable) {
        TargetHistoryStatus::Found if !detail.recent_same_target.is_empty() => {
            for hit in detail.recent_same_target.iter().take(MAX_RENDERED_HISTORY) {
                out.push_str(&format!(
                    "- `{}` failed on `{}`: {}\n",
                    clip(&hit.label, 256),
                    clip(&hit.branch, 80),
                    clip(&hit.url, 512)
                ));
            }
            out.push('\n');
        }
        TargetHistoryStatus::NoneInWindow => {
            out.push_str(&format!(
                "No matching target in the last {MAX_HISTORY_BUILDS} failed builds of this pipeline or repository. \
                 That does not prove the target is stable.\n\n"
            ));
        }
        TargetHistoryStatus::Found | TargetHistoryStatus::Unavailable => {
            out.push_str("Recent same-target history is unavailable. That is not evidence the target is stable.\n\n");
        }
    }
    out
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
    fn format_detailed_brief_reports_fallback() {
        let brief = format_detailed_brief(&FailureDetail::fallback("log_fetch_failed").to_json()).unwrap();
        assert!(brief.contains("CI log collection incomplete: log_fetch_failed"));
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
                log_tail: None,
                context: JobContext::default(),
            }],
            recent_same_target: vec![RecentTargetFailure {
                label: "//foo:bar".into(),
                url: "https://buildkite.com/x/y/builds/8".into(),
                branch: "main".into(),
            }],
            target_history: Some(TargetHistoryStatus::Found),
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
            "failed on `main`",
            "https://buildkite.com/x/y/builds/8",
        ] {
            assert!(brief.contains(needle), "missing {needle}: {brief}");
        }
        for hidden in ["experiment", "treatment", "control arm", "ci_fix_detailed_brief"] {
            assert!(!brief.contains(hidden), "leaked {hidden}: {brief}");
        }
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
            recent_same_target: vec![],
            target_history: Some(TargetHistoryStatus::Unavailable),
        };
        let brief = format_detailed_brief(&detail.to_json()).unwrap();
        assert!(brief.len() <= MAX_BRIEF_CHARS);
        assert!(brief.contains("Do not raise budgets, thresholds or timeouts"));
        assert!(brief.contains("do not add retries; do not skip or tag out tests; do not bypass caches"));
        assert!(brief.contains("stop and report the evidence"));
        assert!(brief.contains("more targets omitted"));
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
        let result = collect_failure_detail(&[first, check("second")], reader).await;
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
            let detail = collect_failure_detail(&checks, reader).await;
            assert!(!FailureDetail::from_json(&detail.json).unwrap().ok);
        }
    }

    #[tokio::test]
    async fn non_bazel_mixed_and_unassociated_jobs_degrade_per_job_instead_of_falling_back() {
        fn mixed_reader(_: boss_github::CiProvider, url: &str) -> Box<dyn crate::CiLogReader> {
            if url.contains("lint") {
                Box::new(crate::FixedContentLogReader::new(
                    "Runner name: bk-lint-1\nRunner OS: linux\ncheckleft: line too long\n",
                ))
            } else if url.contains("ambiguous") {
                Box::new(crate::FixedContentLogReader::new(
                    "thread 'b' panicked at b.rs:1\n//foo:a FAILED in 1.2s\n//foo:b FAILED in 2.3s\n",
                ))
            } else {
                Box::new(crate::FixedContentLogReader::new(
                    "FAIL: //foo:bar (Exit 1)\nassertion failed\n",
                ))
            }
        }
        let mut lint = check("buildkite/lint");
        lint.target_url = "https://buildkite.com/org/pipe/builds/9/lint#job-lint".into();
        lint.provider_job_id = Some("job-lint".into());

        // Non-Bazel job alone succeeds with a bounded log tail.
        let lint_only = collect_failure_detail(std::slice::from_ref(&lint), mixed_reader).await;
        let parsed = FailureDetail::from_json(&lint_only.json).unwrap();
        assert!(parsed.ok, "non-Bazel job must not fall back: {}", lint_only.json);
        assert!(parsed.jobs[0].targets.is_empty());
        assert!(
            parsed.jobs[0]
                .log_tail
                .as_deref()
                .is_some_and(|t| t.contains("checkleft: line too long"))
        );
        let brief = format_detailed_brief(&lint_only.json).expect("rendered brief");
        assert!(brief.contains("buildkite/lint"), "{brief}");
        assert!(brief.contains("bk-lint-1"), "{brief}");
        assert!(brief.contains("checkleft: line too long"), "{brief}");

        // Mixed Bazel + non-Bazel jobs both render without falling back.
        let mixed = collect_failure_detail(&[check("buildkite/bazel"), lint], mixed_reader).await;
        let mixed_parsed = FailureDetail::from_json(&mixed.json).unwrap();
        assert!(mixed_parsed.ok, "mixed gather must not fall back: {}", mixed.json);
        let mixed_brief = format_detailed_brief(&mixed.json).expect("rendered mixed brief");
        assert!(mixed_brief.contains("//foo:bar"), "{mixed_brief}");
        assert!(mixed_brief.contains("buildkite/lint"), "{mixed_brief}");
        assert!(mixed_brief.contains("checkleft: line too long"), "{mixed_brief}");

        // Unassociated diagnostic degrades with a job tail instead of falling back.
        let mut ambiguous = check("buildkite/ambiguous");
        ambiguous.target_url = "https://buildkite.com/org/pipe/builds/9/ambiguous#job-amb".into();
        ambiguous.provider_job_id = Some("job-amb".into());
        let amb = collect_failure_detail(&[ambiguous], mixed_reader).await;
        let amb_parsed = FailureDetail::from_json(&amb.json).unwrap();
        assert!(
            amb_parsed.ok,
            "unassociated diagnostic must not fall back: {}",
            amb.json
        );
        assert_eq!(amb_parsed.jobs[0].targets.len(), 2);
        let amb_brief = format_detailed_brief(&amb.json).expect("rendered ambiguous brief");
        assert!(amb_brief.contains("//foo:a"), "{amb_brief}");
        assert!(amb_brief.contains("//foo:b"), "{amb_brief}");
        assert!(amb_brief.contains("panicked at b.rs:1"), "{amb_brief}");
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

    struct MetadataFailure;
    #[async_trait::async_trait]
    impl crate::CiLogReader for MetadataFailure {
        async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
            Ok("FAIL: //foo:bar\nassertion failed".into())
        }
        async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
            self.read_log_tail(id, 100).await
        }
        async fn read_host(&self, _: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
            anyhow::bail!("metadata unavailable")
        }
        async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
            unreachable!()
        }
        fn worker_cli_invocation_hint(&self, _: &str) -> String {
            String::new()
        }
    }

    #[tokio::test]
    async fn failed_metadata_degrades_host_to_unknown_and_retains_control_evidence() {
        fn reader(_: CiProvider, _: &str) -> Box<dyn crate::CiLogReader> {
            Box::new(MetadataFailure)
        }
        let detail = collect_failure_detail(&[check("ci")], reader).await;
        assert!(detail.first_full_log.unwrap().contains("assertion failed"));
        let parsed = FailureDetail::from_json(&detail.json).unwrap();
        assert!(parsed.ok, "host metadata error must degrade per job: {}", detail.json);
        assert_eq!(parsed.jobs[0].agent, None);
        assert_eq!(parsed.jobs[0].os, None);
        let brief = format_detailed_brief(&detail.json).expect("brief still renders");
        assert!(brief.contains("host/agent: `unknown`; OS: `unknown`"), "{brief}");
        assert!(brief.contains("//foo:bar"), "{brief}");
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

    fn history_reader(url: &str) -> Box<dyn crate::CiLogReader> {
        match url {
            u if u.contains("/builds/8") => Box::new(crate::FixedContentLogReader::new(
                "FAIL: //foo:bar (Exit 1)\nassertion failed\n",
            )),
            u if u.contains("/builds/7") => Box::new(crate::FixedContentLogReader::new(
                "FAIL: //foo:other (Exit 1)\nassertion failed\n",
            )),
            _ => Box::new(
                crate::FixedContentLogReader::new("FAIL: //foo:bar (Exit 1)\nassertion failed\n").with_history(vec![
                    crate::RecentFailedJob {
                        url: "https://buildkite.com/org/pipe/builds/8#old".into(),
                        branch: "main".into(),
                        job_id: "old".into(),
                    },
                    crate::RecentFailedJob {
                        url: "https://buildkite.com/org/pipe/builds/7#diff".into(),
                        branch: "feature/other".into(),
                        job_id: "diff".into(),
                    },
                ]),
            ),
        }
    }

    #[tokio::test]
    async fn history_matches_same_target_on_main_and_ignores_a_different_target() {
        fn reader(_: boss_github::CiProvider, url: &str) -> Box<dyn crate::CiLogReader> {
            history_reader(url)
        }
        let detail = FailureDetail::from_json(&collect_failure_detail(&[check("ci")], reader).await.json).unwrap();
        assert_eq!(detail.target_history, Some(TargetHistoryStatus::Found));
        assert_eq!(detail.recent_same_target.len(), 1);
        assert_eq!(detail.recent_same_target[0].label, "//foo:bar");
        assert_eq!(detail.recent_same_target[0].branch, "main");
        assert!(detail.recent_same_target[0].url.contains("/builds/8"));
        assert!(!detail.recent_same_target.iter().any(|hit| hit.label == "//foo:other"));
        let brief = format_detailed_brief(&detail.to_json()).unwrap();
        assert!(brief.contains("failed on `main`"));
        assert!(brief.contains("/builds/8"));
        assert!(!brief.contains("feature/other"));
    }

    #[tokio::test]
    async fn history_none_in_window_when_only_a_different_target_failed() {
        fn reader(_: boss_github::CiProvider, url: &str) -> Box<dyn crate::CiLogReader> {
            if url.contains("/builds/7") {
                Box::new(crate::FixedContentLogReader::new(
                    "FAIL: //foo:other (Exit 1)\nassertion failed\n",
                ))
            } else {
                Box::new(
                    crate::FixedContentLogReader::new("FAIL: //foo:bar (Exit 1)\nassertion failed\n").with_history(
                        vec![crate::RecentFailedJob {
                            url: "https://buildkite.com/org/pipe/builds/7#diff".into(),
                            branch: "main".into(),
                            job_id: "diff".into(),
                        }],
                    ),
                )
            }
        }
        let detail = FailureDetail::from_json(&collect_failure_detail(&[check("ci")], reader).await.json).unwrap();
        assert_eq!(detail.target_history, Some(TargetHistoryStatus::NoneInWindow));
        assert!(detail.recent_same_target.is_empty());
        let brief = format_detailed_brief(&detail.to_json()).unwrap();
        assert!(brief.contains("does not prove the target is stable"));
        assert!(!brief.contains("failed on `main`"));
    }

    #[tokio::test]
    async fn history_unavailable_does_not_imply_stability() {
        fn reader(_: boss_github::CiProvider, _: &str) -> Box<dyn crate::CiLogReader> {
            Box::new(crate::FixedContentLogReader::new(
                "FAIL: //foo:bar (Exit 1)\nassertion failed\n",
            ))
        }
        let detail = FailureDetail::from_json(&collect_failure_detail(&[check("ci")], reader).await.json).unwrap();
        assert_eq!(detail.target_history, Some(TargetHistoryStatus::Unavailable));
        assert!(detail.recent_same_target.is_empty());
        let brief = format_detailed_brief(&detail.to_json()).unwrap();
        assert!(brief.contains("history is unavailable"));
        assert!(brief.contains("not evidence the target is stable"));
    }
}

#[cfg(test)]
#[path = "failure_detail_evidence_tests.rs"]
mod evidence_tests;
