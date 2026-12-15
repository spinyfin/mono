//! Evidence-based refinement of test failures. History never grants an infra retry.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use chrono::{DateTime, Duration};
use serde_json::Value;

use crate::transient::{Verdict, clean_buildkite_log};
use crate::{BuildkiteLogReader, CiLogReader, PROVIDER_CALL_TIMEOUT, run_capture};

const DEFAULT_BRANCH_WINDOW: Duration = Duration::hours(24);
const MAX_HISTORY_LOGS: usize = 5;

/// Keep the original verdict on missing, slow, or incomplete history. Every
/// persistently failed target needs contradicting history; a green step alone
/// proves nothing.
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
    if let Ok(Ok(Some(passes))) =
        tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.test_pass_evidence(job_id, &labels)).await
    {
        return Verdict::Flaky {
            summary: "flaky test failure".into(),
            evidence: format!("{}\nContradicting passing results: {passes}", verdict.evidence()),
        };
    }
    verdict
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
    /// Different commit on the default branch within the rolling 24h window:
    /// establishes contradicting evidence only when default-branch history shows
    /// the target actually flaked (`FLAKY` summary, or both failed and passed
    /// on the default branch within the window).
    DefaultBranchWindow,
}

fn comparability(
    build: &Value,
    commit: &str,
    default_branch: Option<&str>,
    created_at: Option<&str>,
) -> Option<Comparability> {
    let other_commit = build["commit"].as_str().filter(|s| !s.is_empty())?;
    if !commit.is_empty() && other_commit == commit {
        return Some(Comparability::SameCommit);
    }
    let branch = default_branch.filter(|b| !b.is_empty())?;
    if build["branch"].as_str() != Some(branch) {
        return None;
    }
    let current_ts = DateTime::parse_from_rfc3339(created_at?).ok()?;
    let other_ts = DateTime::parse_from_rfc3339(build["created_at"].as_str()?).ok()?;
    if current_ts.signed_duration_since(other_ts).abs() <= DEFAULT_BRANCH_WINDOW {
        Some(Comparability::DefaultBranchWindow)
    } else {
        None
    }
}

#[derive(Default)]
struct TargetEvidence {
    direct: Option<String>,
    default_branch_pass: Option<String>,
    default_branch_fail: Option<String>,
}

impl TargetEvidence {
    fn resolved(&self) -> Option<String> {
        if let Some(direct) = &self.direct {
            return Some(direct.clone());
        }
        match (&self.default_branch_pass, &self.default_branch_fail) {
            (Some(pass), Some(fail)) => Some(format!("{pass} (also failed on default branch in {fail})")),
            _ => None,
        }
    }
}

struct CandidateJob {
    priority: u8,
    comp: Comparability,
    build_number: u64,
    job_id: String,
    citation: String,
}

pub(crate) async fn buildkite_pass_evidence(
    reader: &BuildkiteLogReader,
    job_id: &str,
    targets: &[String],
) -> Result<Option<String>> {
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
    let mut saw_default_passed = false;
    for build in builds.into_iter().take(20) {
        let Some(number) = build["number"].as_u64() else {
            continue;
        };
        if number == current.number {
            continue;
        }
        let Some(comp) = comparability(
            &build,
            &current.commit,
            current.default_branch.as_deref(),
            current.created_at.as_deref(),
        ) else {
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
                Comparability::DefaultBranchWindow if state == "passed" && !saw_default_passed => {
                    saw_default_passed = true;
                    1
                }
                Comparability::DefaultBranchWindow if state == "failed" => 2,
                Comparability::DefaultBranchWindow => 3,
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
                comp,
                build_number: number,
                job_id: id.to_owned(),
                citation,
            });
        }
    }
    candidates.sort_by_key(|c| c.priority);

    let mut per_target: HashMap<&str, TargetEvidence> = targets
        .iter()
        .map(|t| (t.as_str(), TargetEvidence::default()))
        .collect();
    let mut logs = 0;
    for candidate in candidates {
        if logs >= MAX_HISTORY_LOGS {
            break;
        }
        logs += 1;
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
            if entry.resolved().is_some() {
                continue;
            }
            match candidate.comp {
                Comparability::SameCommit => {
                    if let Some(kind) = target_pass_kind(&log, target) {
                        let suffix = match kind {
                            TargetPassKind::Passed => "",
                            TargetPassKind::Flaky => " (FLAKY)",
                        };
                        entry.direct = Some(format!("{target}{suffix} in {citation}"));
                    }
                }
                Comparability::DefaultBranchWindow => {
                    match target_pass_kind(&log, target) {
                        Some(TargetPassKind::Flaky) => {
                            entry.direct = Some(format!("{target} (FLAKY) in {citation}"));
                        }
                        Some(TargetPassKind::Passed) => {
                            if entry.default_branch_pass.is_none() {
                                entry.default_branch_pass = Some(format!("{target} in {citation}"));
                            }
                        }
                        None => {}
                    }
                    if entry.direct.is_none() && entry.default_branch_fail.is_none() && target_failed(&log, target) {
                        entry.default_branch_fail = Some(citation.clone());
                    }
                }
            }
        }
        if targets.iter().all(|t| per_target[t.as_str()].resolved().is_some()) {
            let evidence: Vec<String> = targets
                .iter()
                .filter_map(|t| per_target[t.as_str()].resolved())
                .collect();
            return Ok(Some(evidence.join("; ")));
        }
    }
    Ok(None)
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

fn target_failed(log: &str, label: &str) -> bool {
    let mut final_status: Option<String> = None;
    for (status, found_label) in log.lines().filter_map(crate::failure_detail::target_from_line) {
        if found_label != label {
            continue;
        }
        match &mut final_status {
            Some(previous) => {
                if status == "FLAKY" || (status == "TIMEOUT" && previous == "FAIL") {
                    *previous = status;
                }
            }
            None => final_status = Some(status),
        }
    }
    matches!(final_status.as_deref(), Some("FAIL" | "TIMEOUT"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transient::{JobEvidence, classify_job, is_ambiguous_for_coordinator};
    use async_trait::async_trait;
    use serde_json::json;

    struct History(Option<String>);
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
        async fn test_pass_evidence(&self, _: &str, _: &[String]) -> Result<Option<String>> {
            Ok(self.0.clone())
        }
    }

    struct TargetFilteredHistory {
        known_passing: Vec<String>,
        citation: String,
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
        async fn test_pass_evidence(&self, _: &str, targets: &[String]) -> Result<Option<String>> {
            if !targets.is_empty() && targets.iter().all(|t| self.known_passing.contains(t)) {
                Ok(Some(format!("{} in {}", targets.join(", "), self.citation)))
            } else {
                Ok(None)
            }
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
    async fn passing_history_refines_tests_without_authorizing_infra_retry() {
        let history = History(Some("//pkg:test PASSED in build 42, commit=abc".into()));
        for log in ["FAIL: //pkg:test (Exit 1)", "TIMEOUT: //pkg:test (Summary)"] {
            let evidence = failure(log);
            let original = classify_job(&evidence);
            let ambiguous = is_ambiguous_for_coordinator(&evidence, &original);
            let verdict = refine_test_failure(original, &history, "job", log).await;
            assert_eq!(verdict.kind(), "flaky");
            assert!(verdict.evidence().contains("build 42, commit=abc"));
            assert!(verdict.evidence().contains(log));
            assert!(!matches!(verdict, Verdict::Transient { .. }));
            assert_eq!(is_ambiguous_for_coordinator(&evidence, &verdict), ambiguous);
        }
    }

    #[tokio::test]
    async fn missing_history_and_mixed_compile_failure_stay_deterministic() {
        let log = "FAIL: //pkg:test (Exit 1)";
        assert_eq!(
            refine_test_failure(classify_job(&failure(log)), &History(None), "j", log)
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
                refine_test_failure(original.clone(), &History(Some("passed".into())), "j", log).await,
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
        let history = TargetFilteredHistory {
            known_passing: vec!["//pkg:broken".into()],
            citation: "build 42, commit=abc".into(),
        };
        let original = classify_job(&failure(log));
        let verdict = refine_test_failure(original, &history, "job", log).await;
        assert_eq!(verdict.kind(), "flaky");
        assert!(verdict.evidence().contains("//pkg:broken in build 42, commit=abc"));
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
            comparability(&build, "current", Some("trunk"), Some("2026-12-14T00:05:00Z")),
            Some(Comparability::DefaultBranchWindow)
        );
        // Exactly 24h apart: still within rolling window.
        assert_eq!(
            comparability(&build, "current", Some("trunk"), Some("2026-12-14T23:55:00Z")),
            Some(Comparability::DefaultBranchWindow)
        );
        // 24h + 1s apart: outside rolling window.
        assert_eq!(
            comparability(&build, "current", Some("trunk"), Some("2026-12-14T23:55:01Z")),
            None
        );
        // Wrong default branch name: rejected.
        assert_eq!(
            comparability(&build, "current", Some("main"), Some("2026-12-14T00:05:00Z")),
            None
        );
        // Different PR branch at a different commit: rejected.
        build["branch"] = json!("another-pr");
        assert_eq!(
            comparability(&build, "current", Some("trunk"), Some("2026-12-14T00:05:00Z")),
            None
        );
        // Identical commit on any branch: comparable without needing timestamps.
        build["commit"] = json!("current");
        assert_eq!(
            comparability(&build, "current", None, None),
            Some(Comparability::SameCommit)
        );
        // Empty commit: rejected.
        build["commit"] = json!("");
        assert_eq!(comparability(&build, "", None, None), None);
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
    async fn pr_regression_with_only_unrelated_green_main_pass_stays_deterministic() {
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
        // Main only has a green pass at a different commit and no flakiness evidence.
        assert!(
            reader
                .test_pass_evidence("current-job", &["//pkg:test".into()])
                .await
                .unwrap()
                .is_none()
        );
        let log = "FAIL: //pkg:test (Exit 1)";
        let original = classify_job(&failure(log));
        assert_eq!(
            refine_test_failure(original, &reader, "current-job", log).await.kind(),
            "deterministic"
        );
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
        assert!(evidence.contains("builds/99#passed-job"));
        assert!(evidence.contains("commit=same-sha"));
        assert!(
            reader
                .test_pass_evidence("current-job", &["//pkg:missing".into()])
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            reader
                .test_pass_evidence("current-job", &["//pkg:test".into(), "//pkg:missing".into()])
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn default_branch_flaky_summary_proves_flakiness_with_citation() {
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
        assert!(evidence.contains("builds/99#flaky-job"), "{evidence}");
        assert!(evidence.contains("commit=main-base"), "{evidence}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn default_branch_fail_and_pass_within_window_proves_flakiness() {
        let dir = tempfile::tempdir().unwrap();
        let reader = write_fake_bk(
            dir.path(),
            r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{"number":100,"commit":"pr-commit","branch":"pr","created_at":"2026-12-14T01:00:00Z","pipeline":{"default_branch":"trunk"},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}]}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{"number":99,"commit":"main-2","branch":"trunk","created_at":"2026-12-14T00:30:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{"id":"passed-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}]},{"number":98,"commit":"main-1","branch":"trunk","created_at":"2026-12-13T23:30:00Z","web_url":"https://buildkite.com/org/p/builds/98","jobs":[{"id":"failed-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"failed","retried":false}]}]' ;;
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
        assert!(evidence.contains("builds/99#passed-job"), "{evidence}");
        assert!(evidence.contains("builds/98#failed-job"), "{evidence}");
    }
}
