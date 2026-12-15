//! Evidence-based refinement of test failures. History never grants an infra retry.

use anyhow::Result;
use serde_json::Value;

use crate::transient::{Verdict, clean_buildkite_log};
use crate::{BuildkiteLogReader, CiLogReader, PROVIDER_CALL_TIMEOUT, run_capture};

/// Keep the original verdict on missing, slow, or incomplete history. Every
/// failed target needs a passing result; a green step alone proves nothing.
pub async fn refine_test_failure(verdict: Verdict, reader: &dyn CiLogReader, job_id: &str, log: &str) -> Verdict {
    if !matches!(&verdict, Verdict::Deterministic { summary, .. } if summary == "test target failed" || summary == "test target timed out")
    {
        return verdict;
    }
    if crate::transient::has_non_test_code_defect(log) {
        return verdict;
    }
    // Use the shared line parser without the brief's display cap.
    let targets: Vec<_> = log
        .lines()
        .filter_map(crate::failure_detail::target_from_line)
        .collect();
    if targets.is_empty()
        || targets
            .iter()
            .any(|(status, _)| !matches!(status.as_str(), "FAIL" | "TIMEOUT" | "FLAKY"))
    {
        return verdict;
    }
    let labels: Vec<_> = targets
        .into_iter()
        .map(|(_, label)| label)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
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

/// Compare identical commits on any branch, or a nearby default-branch
/// baseline: one of the latest eight builds created on the same UTC date.
/// Other-branch results at different commits cannot establish comparability.
fn comparable(build: &Value, commit: &str, default_branch: Option<&str>, created_at: Option<&str>) -> bool {
    let Some(other_commit) = build["commit"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    if !commit.is_empty() && other_commit == commit {
        return true;
    }
    let same_day = created_at
        .and_then(|s| s.get(..10))
        .zip(build["created_at"].as_str().and_then(|s| s.get(..10)))
        .is_some_and(|(a, b)| a == b);
    same_day && default_branch.is_some_and(|branch| !branch.is_empty() && build["branch"].as_str() == Some(branch))
}

pub(crate) async fn buildkite_pass_evidence(
    reader: &BuildkiteLogReader,
    job_id: &str,
    targets: &[String],
) -> Result<Option<String>> {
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
    let mut remaining = targets.to_vec();
    let mut evidence = Vec::new();
    let mut inspected = std::collections::HashSet::new();
    let mut logs = 0;
    for build in builds.into_iter().take(20) {
        let Some(number) = build["number"].as_u64() else {
            continue;
        };
        if number == current.number
            || !comparable(
                &build,
                &current.commit,
                current.default_branch.as_deref(),
                current.created_at.as_deref(),
            )
        {
            continue;
        }
        let Some(jobs) = build["jobs"].as_array() else { continue };
        for prior in jobs {
            let same_step = key.is_some_and(|k| prior["step_key"].as_str() == Some(k))
                || command.is_some_and(|c| prior["command"].as_str() == Some(c));
            if prior["type"] != "script" || !same_step || prior["retried"] == true {
                continue;
            }
            // A target can pass in a job which failed for a different target.
            if !matches!(prior["state"].as_str(), Some("passed" | "failed")) {
                continue;
            }
            let Some(id) = prior["id"].as_str() else { continue };
            if !inspected.insert(id.to_owned()) {
                continue;
            }
            if logs >= 5 {
                return Ok(None);
            }
            logs += 1;
            let history_reader =
                BuildkiteLogReader::with_binary(&reader.binary, &reader.pipeline_slug, number.to_string());
            let Ok(log) = history_reader.read_log_full(id).await else {
                continue;
            };
            let log = clean_buildkite_log(&log);
            let passed: Vec<_> = remaining
                .iter()
                .filter(|label| target_passed(&log, label))
                .cloned()
                .collect();
            if passed.is_empty() {
                continue;
            }
            evidence.push(format!(
                "{} in {}#{} (branch={}, commit={}, current_commit={}, created_at={}, current_created_at={})",
                passed.join(", "),
                build["web_url"].as_str().unwrap_or("unknown build"),
                id,
                build["branch"].as_str().unwrap_or_default(),
                build["commit"].as_str().unwrap_or_default(),
                current.commit,
                build["created_at"].as_str().unwrap_or_default(),
                current.created_at.as_deref().unwrap_or_default()
            ));
            remaining.retain(|label| !passed.contains(label));
            if remaining.is_empty() {
                return Ok(Some(evidence.join("; ")));
            }
        }
    }
    Ok(None)
}

fn target_passed(log: &str, label: &str) -> bool {
    log.lines().any(|line| {
        let mut words = line.split_whitespace();
        if words.next() != Some(label) {
            return false;
        }
        let status = words.next();
        let status = if status == Some("(cached)") {
            words.next()
        } else {
            status
        };
        status == Some("PASSED")
    })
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
        ] {
            let original = classify_job(&failure(log));
            assert_eq!(
                refine_test_failure(original.clone(), &History(Some("passed".into())), "j", log).await,
                original
            );
        }
    }

    #[test]
    fn matching_pass_requires_exact_target_and_real_result() {
        assert!(target_passed("//pkg:test (cached) PASSED in 0.1s", "//pkg:test"));
        assert!(target_passed("//pkg:test PASSED in 1.2s", "//pkg:test"));
        for log in [
            "//pkg:test_more PASSED",
            "//pkg:test FAILED",
            "echo //pkg:test PASSED",
            "//pkg:test PASSEDISH",
            "all tests passed",
        ] {
            assert!(!target_passed(log, "//pkg:test"), "{log}");
        }
    }

    #[test]
    fn comparable_history_rejects_stale_baselines_and_different_pr_commits() {
        let mut build = json!({"commit":"other", "branch":"trunk", "created_at":"2026-12-14T04:00:00Z"});
        assert!(comparable(
            &build,
            "current",
            Some("trunk"),
            Some("2026-12-14T05:00:00Z")
        ));
        assert!(!comparable(
            &build,
            "current",
            Some("main"),
            Some("2026-12-14T05:00:00Z")
        ));
        assert!(!comparable(
            &build,
            "current",
            Some("trunk"),
            Some("2026-12-13T05:00:00Z")
        ));
        build["branch"] = json!("another-pr");
        assert!(!comparable(
            &build,
            "current",
            Some("trunk"),
            Some("2026-12-14T05:00:00Z")
        ));
        build["commit"] = json!("current");
        assert!(comparable(&build, "current", None, None));
        build["commit"] = json!("");
        assert!(!comparable(&build, "", None, None));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_reads_passing_targets_not_just_green_job_state() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("bk");
        std::fs::write(&script, r##"#!/bin/sh
case "$*" in
  'api /pipelines/p/builds/100')
    echo '{"number":100,"commit":"current","branch":"pr","created_at":"2026-12-14T01:00:00Z","pipeline":{"default_branch":"trunk"},"web_url":"https://buildkite.com/org/p/builds/100","jobs":[{"id":"current-job","type":"script","step_key":"branch-test","command":"run-tests.sh","state":"failed"}]}' ;;
  'api /pipelines/p/builds?'*)
    echo '[{"number":99,"commit":"base","branch":"trunk","created_at":"2026-12-14T00:00:00Z","web_url":"https://buildkite.com/org/p/builds/99","jobs":[{"id":"passed-job","type":"script","step_key":"release-test","command":"run-tests.sh","state":"passed","retried":false}]}]' ;;
  'job log --pipeline p --build-number 99 passed-job')
    echo '//pkg:test (cached) PASSED in 0.1s' ;;
  *) exit 1 ;;
esac
"##).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut reader = BuildkiteLogReader::with_binary(script.to_str().unwrap(), "p", "100");
        reader.build_url = Some("https://buildkite.com/org/p/builds/100".into());
        let evidence = reader
            .test_pass_evidence("current-job", &["//pkg:test".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(evidence.contains("builds/99#passed-job"));
        assert!(evidence.contains("commit=base"));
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
}
