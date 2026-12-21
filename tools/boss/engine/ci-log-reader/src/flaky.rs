//! Evidence-based refinement of test failures. History never grants an infra retry.
//!
//! A pass on the same commit can prove the current failure is flaky. A pass on
//! a different commit is baseline context only: the other commit may simply
//! lack this PR's change.

use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use chrono::{DateTime, Duration};
use serde_json::Value;

use crate::transient::{Verdict, clean_buildkite_log};
use crate::{BuildkiteLogReader, CiLogReader, PROVIDER_CALL_TIMEOUT, run_capture};

const RECENT_BUILD_WINDOW: Duration = Duration::hours(24);
const MAX_HISTORY_LOGS: usize = 5;
const CONTRADICTING_RESULTS_HEADING: &str = "Contradicting passing results:";
const BASELINE_CONTEXT_HEADING: &str = "Baseline context from a different commit:";

/// Passing target results from comparable recent builds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestPassEvidence {
    /// Formatted citations keyed by target, from the same commit. A flaky
    /// verdict requires one of these for every persistently failed target.
    pub same_commit: BTreeMap<String, String>,
    /// Formatted citations keyed by target, from a different commit. Shown as
    /// baseline context; never enough on their own to call the failure flaky.
    pub other_commit: BTreeMap<String, String>,
}

impl TestPassEvidence {
    /// One same-commit citation for a single target.
    pub fn same_commit_only(target: impl Into<String>, citation: impl Into<String>) -> Self {
        let target = target.into();
        Self {
            same_commit: BTreeMap::from([(target, citation.into())]),
            other_commit: BTreeMap::new(),
        }
    }

    /// One different-commit citation for a single target.
    pub fn other_commit_only(target: impl Into<String>, citation: impl Into<String>) -> Self {
        let target = target.into();
        Self {
            same_commit: BTreeMap::new(),
            other_commit: BTreeMap::from([(target, citation.into())]),
        }
    }

    fn is_empty(&self) -> bool {
        self.same_commit.is_empty() && self.other_commit.is_empty()
    }

    fn same_commit_covers(&self, labels: &[String]) -> bool {
        !labels.is_empty() && labels.iter().all(|label| self.same_commit.contains_key(label))
    }

    fn same_commit_display(&self) -> String {
        self.same_commit.values().cloned().collect::<Vec<_>>().join("; ")
    }

    fn other_commit_display(&self) -> String {
        self.other_commit.values().cloned().collect::<Vec<_>>().join("; ")
    }
}

/// Keep the original verdict on missing, slow, or incomplete history. A
/// different-commit pass is not contradicting evidence; every persistently
/// failed target needs a same-commit pass before the verdict becomes flaky.
pub async fn refine_test_failure(verdict: Verdict, reader: &dyn CiLogReader, job_id: &str, log: &str) -> Verdict {
    if !matches!(&verdict, Verdict::Deterministic { summary, .. } if summary == "test target failed" || summary == "test target timed out")
    {
        return verdict;
    }
    if crate::transient::has_non_test_code_defect(log) {
        return verdict;
    }
    let Some(labels) = reconciled_failed_targets(log) else {
        return verdict;
    };
    let Ok(Ok(Some(passes))) =
        tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.test_pass_evidence(job_id, &labels)).await
    else {
        return verdict;
    };
    if passes.same_commit_covers(&labels) {
        let mut evidence = format!(
            "{}\n{CONTRADICTING_RESULTS_HEADING} {}",
            verdict.evidence(),
            passes.same_commit_display()
        );
        if !passes.other_commit.is_empty() {
            evidence.push_str(&format!(
                "\n{BASELINE_CONTEXT_HEADING} {}",
                passes.other_commit_display()
            ));
        }
        return Verdict::Flaky {
            summary: "flaky test failure".into(),
            evidence,
        };
    }
    if passes.other_commit.is_empty() {
        return verdict;
    }
    append_evidence_note(verdict, BASELINE_CONTEXT_HEADING, &passes.other_commit_display())
}

fn append_evidence_note(verdict: Verdict, heading: &str, note: &str) -> Verdict {
    match verdict {
        Verdict::Deterministic { summary, evidence } => Verdict::Deterministic {
            summary,
            evidence: format!("{evidence}\n{heading} {note}"),
        },
        other => other,
    }
}

/// Reconcile per-target statuses across the full log without the brief's
/// display cap. Targets that recovered as `FLAKY` on retry do not require
/// historical passes; any non-test status (such as `BUILD_ERROR`) vetoes
/// refinement.
fn reconciled_failed_targets(log: &str) -> Option<Vec<String>> {
    let mut statuses: BTreeMap<String, String> = BTreeMap::new();
    for (status, label) in log.lines().filter_map(crate::failure_detail::target_from_line) {
        if !matches!(status.as_str(), "FAIL" | "TIMEOUT" | "FLAKY") {
            return None;
        }
        match statuses.get_mut(&label) {
            Some(previous) => {
                if status == "FLAKY" || (status == "TIMEOUT" && previous == "FAIL") {
                    *previous = status;
                }
            }
            None => {
                statuses.insert(label, status);
            }
        }
    }
    let labels: Vec<String> = statuses
        .into_iter()
        .filter_map(|(label, status)| matches!(status.as_str(), "FAIL" | "TIMEOUT").then_some(label))
        .collect();
    (!labels.is_empty()).then_some(labels)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comparability {
    /// Identical commit on any branch: a passing or `FLAKY` result is
    /// contradicting evidence by itself.
    SameCommit,
    /// Different commit in the same pipeline and step within 24 hours.
    /// An exact-target pass is baseline context, not proof that the current
    /// failure is flaky, and never permission for an infra retry.
    RecentBuildWindow,
}

fn comparability(build: &Value, commit: &str, created_at: Option<&str>) -> Option<Comparability> {
    let other_commit = build["commit"].as_str().filter(|s| !s.is_empty())?;
    if !commit.is_empty() && other_commit == commit {
        return Some(Comparability::SameCommit);
    }
    let current_ts = DateTime::parse_from_rfc3339(created_at?).ok()?;
    let other_ts = DateTime::parse_from_rfc3339(build["created_at"].as_str()?).ok()?;
    if current_ts.signed_duration_since(other_ts).abs() <= RECENT_BUILD_WINDOW {
        Some(Comparability::RecentBuildWindow)
    } else {
        None
    }
}

struct CandidateJob {
    priority: u8,
    build_number: u64,
    job_id: String,
    citation: String,
    comparability: Comparability,
}

pub(crate) async fn buildkite_pass_evidence(
    reader: &BuildkiteLogReader,
    job_id: &str,
    targets: &[String],
) -> Result<Option<TestPassEvidence>> {
    if targets.is_empty() {
        return Ok(None);
    }
    let current = reader.load_validated_metadata().await?;
    let Some(job) = current.jobs.iter().find(|j| j.id == job_id) else {
        return Ok(None);
    };
    // Dynamically uploaded branch/release steps can use different keys for
    // exactly the same command. Compare the actual script, never name substrings.
    let key = job.step_key.as_deref().filter(|s| !s.is_empty());
    let command = job.command.as_deref().filter(|s| !s.is_empty());
    if key.is_none() && command.is_none() {
        return Ok(None);
    }
    let path = format!("/pipelines/{}/builds?per_page=12", reader.pipeline_slug);
    let output = run_capture(&reader.binary, &["api", &path]).await?;
    let mut builds: Vec<Value> = serde_json::from_str(&output)?;
    if let Some(branch) = current.default_branch.as_deref().filter(|b| !b.is_empty()) {
        // JSON serialization is not URL encoding. Only put branch names into
        // the query after percent-encoding their UTF-8 bytes.
        let encoded: String = branch.bytes().map(|b| format!("%{b:02X}")).collect();
        let path = format!("/pipelines/{}/builds?branch={encoded}&per_page=8", reader.pipeline_slug);
        if let Ok(output) = run_capture(&reader.binary, &["api", &path]).await
            && let Ok(extra) = serde_json::from_str::<Vec<Value>>(&output)
        {
            builds.extend(extra);
        }
    }

    let mut inspected = HashSet::new();
    let mut candidates = Vec::new();
    let mut saw_recent_passed = false;
    for build in builds.into_iter().take(20) {
        let Some(number) = build["number"].as_u64() else {
            continue;
        };
        if number == current.number {
            continue;
        }
        let Some(comp) = comparability(&build, &current.commit, current.created_at.as_deref()) else {
            continue;
        };
        let Some(jobs) = build["jobs"].as_array() else { continue };
        for prior in jobs {
            let same_step = key.is_some_and(|k| prior["step_key"].as_str() == Some(k))
                || command.is_some_and(|c| prior["command"].as_str() == Some(c));
            if prior["type"] != "script" || !same_step || prior["retried"] == true {
                continue;
            }
            // A target can pass in a job which failed for a different target.
            let Some(state) = prior["state"].as_str() else { continue };
            if !matches!(state, "passed" | "failed") {
                continue;
            }
            let Some(id) = prior["id"].as_str() else { continue };
            if !inspected.insert(id.to_owned()) {
                continue;
            }
            let priority = match comp {
                Comparability::SameCommit => 0,
                Comparability::RecentBuildWindow if state == "passed" && !saw_recent_passed => {
                    saw_recent_passed = true;
                    1
                }
                Comparability::RecentBuildWindow if state == "failed" => 2,
                Comparability::RecentBuildWindow => 3,
            };
            let citation = format!(
                "{}#{id} (branch={}, commit={}, current_commit={}, created_at={}, current_created_at={})",
                build["web_url"].as_str().unwrap_or("unknown build"),
                build["branch"].as_str().unwrap_or_default(),
                build["commit"].as_str().unwrap_or_default(),
                current.commit,
                build["created_at"].as_str().unwrap_or_default(),
                current.created_at.as_deref().unwrap_or_default()
            );
            candidates.push(CandidateJob {
                priority,
                build_number: number,
                job_id: id.to_owned(),
                citation,
                comparability: comp,
            });
        }
    }
    candidates.sort_by_key(|c| c.priority);

    struct PerTarget {
        same_commit: Option<String>,
        other_commit: Option<String>,
    }
    let mut per_target: BTreeMap<&str, PerTarget> = targets
        .iter()
        .map(|t| {
            (
                t.as_str(),
                PerTarget {
                    same_commit: None,
                    other_commit: None,
                },
            )
        })
        .collect();
    for candidate in candidates.into_iter().take(MAX_HISTORY_LOGS) {
        // Same-commit candidates sort first. Remaining recent-window logs are
        // unused once every target already has other-commit baseline context.
        if candidate.comparability == Comparability::RecentBuildWindow
            && targets.iter().all(|t| per_target[t.as_str()].other_commit.is_some())
        {
            break;
        }
        let history_reader = BuildkiteLogReader::with_binary(
            &reader.binary,
            &reader.pipeline_slug,
            candidate.build_number.to_string(),
        );
        let Ok(log) = history_reader.read_log_full(&candidate.job_id).await else {
            continue;
        };
        let log = clean_buildkite_log(&log);
        let citation = &candidate.citation;
        for target in targets {
            let entry = per_target.get_mut(target.as_str()).expect("target initialized");
            let slot = match candidate.comparability {
                Comparability::SameCommit => &mut entry.same_commit,
                Comparability::RecentBuildWindow => &mut entry.other_commit,
            };
            if slot.is_some() {
                continue;
            }
            if let Some(kind) = target_pass_kind(&log, target) {
                let suffix = match kind {
                    TargetPassKind::Passed => "",
                    TargetPassKind::Flaky => " (FLAKY)",
                };
                *slot = Some(format!("{target}{suffix} in {citation}"));
            }
        }
        if targets.iter().all(|t| per_target[t.as_str()].same_commit.is_some()) {
            break;
        }
    }
    let mut evidence = TestPassEvidence::default();
    for target in targets {
        let entry = &per_target[target.as_str()];
        if let Some(citation) = &entry.same_commit {
            evidence.same_commit.insert(target.clone(), citation.clone());
        }
        if let Some(citation) = &entry.other_commit {
            evidence.other_commit.insert(target.clone(), citation.clone());
        }
    }
    Ok((!evidence.is_empty()).then_some(evidence))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetPassKind {
    Passed,
    Flaky,
}

fn has_status_token(rest: &str, token: &str) -> bool {
    rest.strip_prefix(token)
        .is_some_and(|after| after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == ',' || c == '('))
}

fn target_summary_pass_kind(line: &str, label: &str) -> Option<TargetPassKind> {
    let trimmed = line.trim();
    let after_label = trimmed.strip_prefix(label)?;
    if !after_label.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = after_label.trim_start();
    let rest = rest.strip_prefix("(cached)").map_or(rest, str::trim_start);
    if has_status_token(rest, "PASSED") {
        Some(TargetPassKind::Passed)
    } else if has_status_token(rest, "FLAKY") {
        Some(TargetPassKind::Flaky)
    } else {
        None
    }
}

fn target_pass_kind(log: &str, label: &str) -> Option<TargetPassKind> {
    let mut saw_passed = false;
    for line in log.lines() {
        match target_summary_pass_kind(line, label) {
            Some(TargetPassKind::Flaky) => return Some(TargetPassKind::Flaky),
            Some(TargetPassKind::Passed) => saw_passed = true,
            None => {}
        }
    }
    saw_passed.then_some(TargetPassKind::Passed)
}

#[cfg(test)]
fn target_passed(log: &str, label: &str) -> bool {
    target_pass_kind(log, label).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transient::{JobEvidence, classify_job, is_ambiguous_for_coordinator};
    use async_trait::async_trait;
    use serde_json::json;

    enum History {
        SameCommit(&'static str),
        OtherCommit(&'static str),
        None,
        Unavailable,
    }

    #[async_trait]
    impl CiLogReader for History {
        async fn read_log_tail(&self, _: &str, _: usize) -> Result<String> {
            unreachable!()
        }
        async fn read_log_full(&self, _: &str) -> Result<String> {
            unreachable!()
        }
        async fn retrigger(&self, _: &str) -> Result<String> {
            unreachable!()
        }
        fn worker_cli_invocation_hint(&self, _: &str) -> String {
            unreachable!()
        }
        async fn test_pass_evidence(&self, _: &str, _: &[String]) -> Result<Option<TestPassEvidence>> {
            match self {
                Self::SameCommit(citation) => Ok(Some(TestPassEvidence::same_commit_only("//pkg:test", *citation))),
                Self::OtherCommit(citation) => Ok(Some(TestPassEvidence::other_commit_only("//pkg:test", *citation))),
                Self::None => Ok(None),
                Self::Unavailable => Err(anyhow::anyhow!("history unavailable")),
            }
        }
    }

    struct TargetFilteredHistory {
        known_passing: Vec<String>,
        citation: String,
        same_commit: bool,
    }

    impl TargetFilteredHistory {
        fn same_commit(known_passing: Vec<String>, citation: &str) -> Self {
            Self {
                known_passing,
                citation: citation.to_owned(),
                same_commit: true,
            }
        }
    }

    #[async_trait]
    impl CiLogReader for TargetFilteredHistory {
        async fn read_log_tail(&self, _: &str, _: usize) -> Result<String> {
            unreachable!()
        }
        async fn read_log_full(&self, _: &str) -> Result<String> {
            unreachable!()
        }
        async fn retrigger(&self, _: &str) -> Result<String> {
            unreachable!()
        }
        fn worker_cli_invocation_hint(&self, _: &str) -> String {
            unreachable!()
        }
        async fn test_pass_evidence(&self, _: &str, targets: &[String]) -> Result<Option<TestPassEvidence>> {
            if targets.is_empty() || !targets.iter().all(|t| self.known_passing.contains(t)) {
                return Ok(None);
            }
            let mut evidence = TestPassEvidence::default();
            for target in targets {
                let citation = format!("{target} in {}", self.citation);
                if self.same_commit {
                    evidence.same_commit.insert(target.clone(), citation);
                } else {
                    evidence.other_commit.insert(target.clone(), citation);
                }
            }
            Ok(Some(evidence))
        }
    }

    fn failure(log: &str) -> JobEvidence {
        JobEvidence {
            state: "failed".into(),
            exit_status: Some(1),
            signal_reason: None,
            log_tail: Some(log.into()),
        }
    }

    #[tokio::test]
    async fn same_commit_pass_refines_tests_without_authorizing_infra_retry() {
        let history = History::SameCommit("//pkg:test PASSED in build 42, commit=abc");
        for log in ["FAIL: //pkg:test (Exit 1)", "TIMEOUT: //pkg:test (Summary)"] {
            let evidence = failure(log);
            let original = classify_job(&evidence);
            let ambiguous = is_ambiguous_for_coordinator(&evidence, &original);
            let verdict = refine_test_failure(original, &history, "job", log).await;
            assert_eq!(verdict.kind(), "flaky");
            assert!(verdict.evidence().contains(CONTRADICTING_RESULTS_HEADING));
            assert!(verdict.evidence().contains("build 42, commit=abc"));
            assert!(verdict.evidence().contains(log));
            assert!(!matches!(verdict, Verdict::Transient { .. }));
            assert_eq!(is_ambiguous_for_coordinator(&evidence, &verdict), ambiguous);
        }
    }

    #[tokio::test]
    async fn pr_regression_with_passing_main_stays_deterministic() {
        let history = History::OtherCommit(
            "//pkg:test in https://buildkite.com/org/p/builds/99#passed-job (branch=trunk, commit=main-base, current_commit=pr-commit)",
        );
        let log = "FAIL: //pkg:test (Exit 1)";
        let original = classify_job(&failure(log));
        let verdict = refine_test_failure(original.clone(), &history, "job", log).await;
        assert_eq!(verdict.kind(), "deterministic");
        assert_eq!(verdict.summary(), original.summary());
        assert!(verdict.evidence().contains(BASELINE_CONTEXT_HEADING));
        assert!(verdict.evidence().contains("commit=main-base"));
        assert!(!verdict.evidence().contains(CONTRADICTING_RESULTS_HEADING));
        assert!(!matches!(verdict, Verdict::Transient { .. }));
    }

    #[tokio::test]
    async fn pr_regression_with_other_pr_branch_pass_stays_deterministic() {
        let history = History::OtherCommit(
            "//pkg:test in https://buildkite.com/org/p/builds/99#passed-job (branch=another-pr, commit=other-sha, current_commit=pr-commit)",
        );
        let log = "FAIL: //pkg:test (Exit 1)";
        let verdict = refine_test_failure(classify_job(&failure(log)), &history, "job", log).await;
        assert_eq!(verdict.kind(), "deterministic");
        assert!(verdict.evidence().contains(BASELINE_CONTEXT_HEADING));
        assert!(verdict.evidence().contains("branch=another-pr"));
        assert!(!verdict.evidence().contains(CONTRADICTING_RESULTS_HEADING));
    }

    #[tokio::test]
    async fn missing_history_and_mixed_compile_failure_stay_deterministic() {
        let log = "FAIL: //pkg:test (Exit 1)";
        assert_eq!(
            refine_test_failure(classify_job(&failure(log)), &History::None, "j", log)
                .await
                .kind(),
            "deterministic"
        );
        assert_eq!(
            refine_test_failure(classify_job(&failure(log)), &History::Unavailable, "j", log)
                .await
                .kind(),
            "deterministic"
        );
        for log in [
            "error[E0308]: wrong type",
            "FAIL: //pkg:test\nerror[E0308]: wrong type",
            "FAIL: //pkg:test\nERROR: /src/BUILD: bad rule",
            "FAIL: //pkg:test\nERROR: //pkg:other: build failed",
        ] {
            let original = classify_job(&failure(log));
            assert_eq!(
                refine_test_failure(original.clone(), &History::SameCommit("passed"), "j", log).await,
                original
            );
        }
    }

    #[tokio::test]
    async fn recovered_flaky_target_in_current_job_does_not_block_refinement() {
        // //pkg:broken failed persistently and has passing history;
        // //pkg:recovered failed on attempt 1 then passed as FLAKY on retry,
        // and has NO history. Only //pkg:broken should require history.
        let log = "\
FAIL: //pkg:recovered (Exit 1)
FAIL: //pkg:broken (Exit 1)
//pkg:recovered FLAKY, failed in 1 out of 2 in 1.2s
//pkg:broken FAILED in 0.5s";
        let history = TargetFilteredHistory::same_commit(vec!["//pkg:broken".into()], "build 42, commit=abc");
        let original = classify_job(&failure(log));
        let verdict = refine_test_failure(original, &history, "job", log).await;
        assert_eq!(verdict.kind(), "flaky");
        assert!(verdict.evidence().contains("//pkg:broken in build 42, commit=abc"));
    }

    #[tokio::test]
    async fn failures_before_classifier_window_still_veto_refinement() {
        let history = TargetFilteredHistory::same_commit(vec!["//pkg:recent".into()], "build 42");
        let tail = "FAIL: //pkg:recent (Exit 1)";
        for early in ["FAIL: //pkg:unknown (Exit 1)", "ERROR: //pkg:broken: build failed"] {
            let log = format!("{early}\n{}\n{tail}", "progress\n".repeat(6_000));
            let verdict = refine_test_failure(classify_job(&failure(tail)), &history, "job", &log).await;
            assert_eq!(verdict.kind(), "deterministic");
        }
    }

    #[test]
    fn matching_pass_requires_exact_target_and_real_result() {
        assert!(target_passed("//pkg:test (cached) PASSED in 0.1s", "//pkg:test"));
        assert!(target_passed("//pkg:test PASSED in 1.2s", "//pkg:test"));
        assert!(target_passed(
            "//pkg:test FLAKY, failed in 1 out of 2 in 3.4s",
            "//pkg:test"
        ));
        assert!(target_passed(
            "//pkg:test (cached) FLAKY, failed in 1 out of 2 in 0.2s",
            "//pkg:test"
        ));
        assert!(target_passed("//pkg:test FLAKY", "//pkg:test"));
        assert_eq!(
            target_pass_kind("//pkg:test FLAKY, failed in 1 out of 2 in 3.4s", "//pkg:test"),
            Some(TargetPassKind::Flaky)
        );
        for log in [
            "//pkg:test_more PASSED",
            "//pkg:test_more FLAKY, failed in 1 out of 2",
            "//pkg:test FAILED",
            "echo //pkg:test PASSED",
            "echo //pkg:test FLAKY",
            "//pkg:test PASSEDISH",
            "//pkg:test FLAKYISH",
            "FLAKY: //pkg:test",
            "all tests passed",
        ] {
            assert!(!target_passed(log, "//pkg:test"), "{log}");
        }
    }

    #[test]
    fn comparability_uses_rolling_24h_window_across_utc_midnight() {
        let mut build = json!({
            "commit": "other",
            "branch": "trunk",
            "created_at": "2026-12-13T23:55:00Z"
        });
        // 10 minutes apart across UTC midnight: comparable within 24h window.
        assert_eq!(
            comparability(&build, "current", Some("2026-12-14T00:05:00Z")),
            Some(Comparability::RecentBuildWindow)
        );
        // Exactly 24h apart: still within rolling window.
        assert_eq!(
            comparability(&build, "current", Some("2026-12-14T23:55:00Z")),
            Some(Comparability::RecentBuildWindow)
        );
        // 24h + 1s apart: outside rolling window.
        assert_eq!(comparability(&build, "current", Some("2026-12-14T23:55:01Z")), None);
        // Recent builds do not depend on the default branch name.
        assert_eq!(
            comparability(&build, "current", Some("2026-12-14T00:05:00Z")),
            Some(Comparability::RecentBuildWindow)
        );
        // Different PR branch at a different commit: comparable within the window.
        build["branch"] = json!("another-pr");
        assert_eq!(
            comparability(&build, "current", Some("2026-12-14T00:05:00Z")),
            Some(Comparability::RecentBuildWindow)
        );
        // Identical commit on any branch: comparable without needing timestamps.
        build["commit"] = json!("current");
        assert_eq!(comparability(&build, "current", None), Some(Comparability::SameCommit));
        // Empty commit: rejected.
        build["commit"] = json!("");
        assert_eq!(comparability(&build, "", None), None);
    }

    #[cfg(unix)]
    fn write_fake_bk(dir: &std::path::Path, script_body: &str) -> BuildkiteLogReader {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("bk");
        std::fs::write(&script, script_body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut reader = BuildkiteLogReader::with_binary(script.to_str().unwrap(), "p", "100");
        reader.build_url = Some("https://buildkite.com/org/p/builds/100".into());
        reader
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recent_default_branch_pass_is_baseline_not_flaky() {
        let dir = tempfile::tempdir().unwrap();
        let reader = write_fake_bk(
            dir.path(),
            r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{"number":100,"commit":"pr-commit","branch":"pr","created_at":"2026-12-14T01:00:00Z","pipeline":{"default_branch":"trunk"},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}]}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{"number":99,"commit":"main-base","branch":"trunk","created_at":"2026-12-14T00:00:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{"id":"passed-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}]}]' ;;
  'job log --pipeline p --build-number 99 passed-job')
    echo '//pkg:test (cached) PASSED in 0.1s' ;;
  *) exit 1 ;;
esac
"##,
        );
        let evidence = reader
            .test_pass_evidence("current-job", &["//pkg:test".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(evidence.same_commit.is_empty(), "{evidence:?}");
        assert!(
            evidence.other_commit["//pkg:test"].contains("builds/99#passed-job"),
            "{evidence:?}"
        );
        let log = "FAIL: //pkg:test (Exit 1)";
        let original = classify_job(&failure(log));
        let verdict = refine_test_failure(original, &reader, "current-job", log).await;
        assert_eq!(verdict.kind(), "deterministic");
        assert!(verdict.evidence().contains(BASELINE_CONTEXT_HEADING));
        assert!(!verdict.evidence().contains(CONTRADICTING_RESULTS_HEADING));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_commit_pass_proves_flakiness_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let reader = write_fake_bk(
            dir.path(),
            r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{"number":100,"commit":"same-sha","branch":"pr","created_at":"2026-12-14T01:00:00Z","pipeline":{"default_branch":"trunk"},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}]}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{"number":99,"commit":"same-sha","branch":"pr","created_at":"2026-12-14T00:30:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{"id":"passed-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"passed","retried":false}]}]' ;;
  'job log --pipeline p --build-number 99 passed-job')
    echo '//pkg:test (cached) PASSED in 0.1s' ;;
  *) exit 1 ;;
esac
"##,
        );
        let evidence = reader
            .test_pass_evidence("current-job", &["//pkg:test".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(
            evidence.same_commit["//pkg:test"].contains("builds/99#passed-job"),
            "{evidence:?}"
        );
        assert!(
            evidence.same_commit["//pkg:test"].contains("commit=same-sha"),
            "{evidence:?}"
        );
        assert!(evidence.other_commit.is_empty(), "{evidence:?}");
        assert!(
            reader
                .test_pass_evidence("current-job", &["//pkg:missing".into()])
                .await
                .unwrap()
                .is_none()
        );
        let mixed = reader
            .test_pass_evidence("current-job", &["//pkg:test".into(), "//pkg:missing".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(mixed.same_commit.contains_key("//pkg:test"), "{mixed:?}");
        assert!(!mixed.same_commit.contains_key("//pkg:missing"), "{mixed:?}");
        let log = "FAIL: //pkg:test (Exit 1)";
        let verdict = refine_test_failure(classify_job(&failure(log)), &reader, "current-job", log).await;
        assert_eq!(verdict.kind(), "flaky");
        assert!(verdict.evidence().contains(CONTRADICTING_RESULTS_HEADING));
        assert!(!matches!(verdict, Verdict::Transient { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn default_branch_flaky_summary_is_baseline_context() {
        let dir = tempfile::tempdir().unwrap();
        let reader = write_fake_bk(
            dir.path(),
            r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{"number":100,"commit":"pr-commit","branch":"pr","created_at":"2026-12-14T00:05:00Z","pipeline":{"default_branch":"trunk"},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}]}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{"number":99,"commit":"main-base","branch":"trunk","created_at":"2026-12-13T23:55:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{"id":"flaky-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}]}]' ;;
  'job log --pipeline p --build-number 99 flaky-job')
    echo '//pkg:test FLAKY, failed in 1 out of 2 in 2.3s' ;;
  *) exit 1 ;;
esac
"##,
        );
        let evidence = reader
            .test_pass_evidence("current-job", &["//pkg:test".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(evidence.same_commit.is_empty(), "{evidence:?}");
        assert!(
            evidence.other_commit["//pkg:test"].contains("builds/99#flaky-job"),
            "{evidence:?}"
        );
        assert!(
            evidence.other_commit["//pkg:test"].contains("commit=main-base"),
            "{evidence:?}"
        );
        let log = "FAIL: //pkg:test (Exit 1)";
        let verdict = refine_test_failure(classify_job(&failure(log)), &reader, "current-job", log).await;
        assert_eq!(verdict.kind(), "deterministic");
        assert!(verdict.evidence().contains(BASELINE_CONTEXT_HEADING));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recent_other_branch_pass_is_baseline_not_flaky() {
        let dir = tempfile::tempdir().unwrap();
        let reader = write_fake_bk(
            dir.path(),
            r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{"number":100,"commit":"pr-commit","branch":"pr","created_at":"2026-12-14T01:00:00Z","pipeline":{"default_branch":"trunk"},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}]}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{"number":99,"commit":"main-2","branch":"another-pr","created_at":"2026-12-14T00:30:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{"id":"passed-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}]},{"number":98,"commit":"main-1","branch":"another-pr","created_at":"2026-12-13T23:30:00Z","web_url":"https://buildkite.com/org/p/builds/98","jobs":[{"id":"failed-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"failed","retried":false}]}]' ;;
  'job log --pipeline p --build-number 99 passed-job')
    echo '//pkg:test PASSED in 0.4s' ;;
  'job log --pipeline p --build-number 98 failed-job')
    echo 'FAIL: //pkg:test (Exit 1)' ;;
  *) exit 1 ;;
esac
"##,
        );
        let evidence = reader
            .test_pass_evidence("current-job", &["//pkg:test".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(evidence.same_commit.is_empty(), "{evidence:?}");
        assert!(
            evidence.other_commit["//pkg:test"].contains("builds/99#passed-job"),
            "{evidence:?}"
        );
        assert!(
            evidence.other_commit["//pkg:test"].contains("branch=another-pr"),
            "{evidence:?}"
        );
        let log = "FAIL: //pkg:test (Exit 1)";
        let verdict = refine_test_failure(classify_job(&failure(log)), &reader, "current-job", log).await;
        assert_eq!(verdict.kind(), "deterministic");
        assert!(verdict.evidence().contains(BASELINE_CONTEXT_HEADING));
        assert!(!verdict.evidence().contains(CONTRADICTING_RESULTS_HEADING));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn later_recent_window_logs_are_not_fetched_once_other_commit_covers() {
        let dir = tempfile::tempdir().unwrap();
        let fetched = dir.path().join("fetched-logs");
        let fetched_path = fetched.display();
        let reader = write_fake_bk(
            dir.path(),
            &format!(
                r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{{"number":100,"commit":"pr-commit","branch":"pr","created_at":"2026-12-14T01:00:00Z","pipeline":{{"default_branch":"trunk"}},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}}]}}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{{"number":99,"commit":"main-base","branch":"trunk","created_at":"2026-12-14T00:45:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{{"id":"first-pass","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}}]}},{{"number":98,"commit":"main-older","branch":"trunk","created_at":"2026-12-14T00:30:00Z","web_url":"https://buildkite.com/org/p/builds/98","jobs":[{{"id":"later-fail","type":"script","step_key":"release-test","command":"run-tests.sh","state":"failed","retried":false}}]}},{{"number":97,"commit":"main-oldest","branch":"trunk","created_at":"2026-12-14T00:15:00Z","web_url":"https://buildkite.com/org/p/builds/97","jobs":[{{"id":"later-pass","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}}]}}]' ;;
  'job log --pipeline p --build-number 99 first-pass')
    printf '%s\n' '99 first-pass' >> '{fetched_path}'
    echo '//pkg:test PASSED in 0.1s' ;;
  'job log --pipeline p --build-number 98 later-fail')
    printf '%s\n' '98 later-fail' >> '{fetched_path}'
    echo 'FAIL: //pkg:test (Exit 1)' ;;
  'job log --pipeline p --build-number 97 later-pass')
    printf '%s\n' '97 later-pass' >> '{fetched_path}'
    echo '//pkg:test PASSED in 0.2s' ;;
  *) exit 1 ;;
esac
"##
            ),
        );
        let evidence = reader
            .test_pass_evidence("current-job", &["//pkg:test".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(evidence.same_commit.is_empty(), "{evidence:?}");
        assert!(
            evidence.other_commit["//pkg:test"].contains("builds/99#first-pass"),
            "{evidence:?}"
        );
        let fetched_logs = std::fs::read_to_string(&fetched).unwrap_or_default();
        assert_eq!(fetched_logs.trim(), "99 first-pass", "{fetched_logs}");
    }
}
