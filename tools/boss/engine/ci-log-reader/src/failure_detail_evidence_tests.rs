//! Buildkite log regression cases, with repository paths and names anonymized.
use super::*;
use crate::{CiLogReader, CiProvider};

const COMPILE_LOG: &str = "\
Agent: build-linux-2
ERROR: /build/repo/pkg/BUILD.bazel:4:13: Compiling Rust rlib //pkg:lib failed (Exit 1)
error[E0308]: mismatched types
  --> pkg/lib.rs:8:5
   | expected u32, found &str
FAILED: //pkg:lib
INFO: Elapsed time: 14.2s
";
const TEST_LOG: &str = "\
FAIL: //pkg:unit_test (Exit 101)
  /cache/execroot/repo/bazel-out/k8-fastbuild/testlogs/pkg/unit_test/test.log
==================== Test output for //pkg:unit_test:
running 2 tests
test tests::saves_record ... FAILED
thread 'tests::saves_record' panicked at pkg/lib.rs:42:9:
assertion `left == right` failed
  left: 1
 right: 2
failures:
    tests::saves_record
test result: FAILED. 1 passed; 1 failed
================================================================================
//pkg:unit_test FAILED in 0.2s
";
const DISK_FULL_LOG: &str = "\
ERROR: /build/repo/pkg/BUILD.bazel:4:13: Compiling Rust rlib //pkg:lib failed (Exit 1)
rustc-LLVM ERROR: IO failure on output stream: No space left on device
error: could not compile `example` (lib)
FAILED: Build did NOT complete successfully
";

fn check(id: &str) -> RequiredCheckFailure {
    RequiredCheckFailure::builder()
        .name("buildkite/ci")
        .conclusion("FAILURE")
        .target_url(format!("https://buildkite.com/org/pipe/builds/42#{id}"))
        .provider(CiProvider::Buildkite)
        .provider_job_id(id)
        .build()
}

fn brief(log: &str) -> String {
    let detail = FailureDetail::builder()
        .ok(true)
        .jobs(vec![parse_job(&check("job"), log)])
        .build();
    format_detailed_brief(&detail.to_json()).unwrap()
}

#[test]
fn compile_error_keeps_target_and_first_diagnostic_before_long_footer() {
    let output = brief(&format!("{COMPILE_LOG}{}", "uploading artifact\n".repeat(200)));
    for expected in [
        "//pkg:lib",
        "error[E0308]",
        "expected u32",
        "build: `42`",
        "Reproduce only the failing targets",
        "Do not run full Bazel or Clippy sweeps",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
    assert!(output.len() <= MAX_BRIEF_CHARS);
}

#[test]
fn failed_test_retains_name_assertion_and_test_log_tail() {
    let output = brief(TEST_LOG);
    for expected in [
        "//pkg:unit_test",
        "tests::saves_record",
        "left: 1",
        "1 passed; 1 failed",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
    let long = TEST_LOG.replace("failures:", &format!("{}failures:", "test output\n".repeat(100)));
    let output = brief(&long);
    assert!(output.contains("left: 1"));
    assert!(output.contains("1 passed; 1 failed"));
    assert!(output.len() <= MAX_BRIEF_CHARS);
}

#[test]
fn disk_full_uses_shared_infrastructure_classifier() {
    let output = brief(DISK_FULL_LOG);
    assert!(output.contains("disk_full"), "{output}");
    assert!(output.contains("No space left on device"));
    assert!(output.contains("do not reproduce locally"));
    assert!(!brief(COMPILE_LOG).contains("Infrastructure classification"));
    let mixed = format!("{DISK_FULL_LOG}error[E0308]: mismatched types\n");
    assert!(!brief(&mixed).contains("Infrastructure classification"));
}

struct Unavailable;
#[async_trait::async_trait]
impl CiLogReader for Unavailable {
    async fn read_log_tail(&self, id: &str, _: usize) -> anyhow::Result<String> {
        if id == "unavailable" {
            anyhow::bail!("Buildkite authentication unavailable: login required")
        }
        Ok(COMPILE_LOG.into())
    }
    async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
        self.read_log_tail(id, 100).await
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test]
async fn fetch_failure_is_explicit_and_does_not_discard_other_jobs() {
    fn reader(_: CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(Unavailable)
    }
    let detail = collect_failure_detail(&[check("ok"), check("unavailable")], reader).await;
    let output = format_detailed_brief(&detail.json).unwrap();
    for expected in [
        "CI job log could not be fetched",
        "Buildkite authentication unavailable: login required",
        "#unavailable",
        "error[E0308]",
        "CI log collection incomplete",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
}

#[test]
fn legacy_snapshot_still_renders_without_new_metadata() {
    let json = r#"{"ok":true,"jobs":[{"name":"ci","conclusion":"FAILURE","url":"url","provider":"buildkite"}]}"#;
    let output = format_detailed_brief(json).unwrap();
    assert!(output.contains("started: `unavailable`; finished: `unavailable`"));
}

struct WithMetadata;
#[async_trait::async_trait]
impl CiLogReader for WithMetadata {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        Ok(COMPILE_LOG.into())
    }
    async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
        self.read_log_tail(id, 100).await
    }
    async fn read_build_record(&self) -> anyhow::Result<Option<crate::BuildkiteBuild>> {
        Ok(Some(crate::BuildkiteBuild {
            commit: String::new(),
            number: 42,
            jobs: vec![crate::BuildkiteJob {
                id: "job".into(),
                name: Some("Bazel build and test".into()),
                agent_name: Some("ci-host".into()),
                started_at: Some("2026-12-06T10:00:00Z".into()),
                finished_at: Some("2026-12-06T10:01:00Z".into()),
                ..Default::default()
            }],
            ..Default::default()
        }))
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test]
async fn metadata_reaches_the_persisted_brief() {
    fn reader(_: CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(WithMetadata)
    }
    let detail = collect_failure_detail(&[check("job")], reader).await;
    let output = format_detailed_brief(&detail.json).unwrap();
    for expected in [
        "Bazel build and test",
        "build: `42`",
        "2026-12-06T10:00:00Z",
        "2026-12-06T10:01:00Z",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
}

#[path = "failure_detail_recorded_logs.rs"]
mod recorded;

#[test]
fn recorded_buildkite_logs_retain_the_decisive_failures() {
    let compile = brief(recorded::COMPILE);
    assert!(compile.contains("//tools/boss/engine/work-db:work_db_test"));
    assert!(compile.contains("error[E0308]"));
    let test = brief(recorded::TEST);
    assert!(test.contains("//tools/boss/engine/app:app_test"));
    assert!(test.contains("an_answer_that_launches_work_is_not_queued_behind_a_slow_cube_lease"));
    assert!(test.contains("212 passed; 1 failed"));
    let disk = brief(recorded::DISK_FULL);
    assert!(disk.contains("disk_full"));
    assert!(disk.contains("No space left on device"));
}

#[test]
fn test_log_excerpt_keeps_ending_when_tail_lines_are_long() {
    let long_payload = format!("left: {}✓", "a".repeat(300));
    let mut lines = vec![
        "FAIL: //pkg:long_test (Exit 101)".to_owned(),
        "==================== Test output for //pkg:long_test:".to_owned(),
        "thread 'tests::big' panicked at pkg/lib.rs:10:5:".to_owned(),
        "assertion `left == right` failed".to_owned(),
    ];
    for i in 0..30 {
        lines.push(format!("verbose setup line {i}"));
    }
    lines.push(long_payload.clone());
    lines.push(long_payload);
    lines.push("failures:".to_owned());
    lines.push("    tests::big".to_owned());
    lines.push("test result: FAILED. 0 passed; 1 failed; 0 ignored".to_owned());
    lines.push("================================================================================".to_owned());
    lines.push("//pkg:long_test FAILED in 1.0s".to_owned());

    let log = lines.join("\n");
    let job = parse_job(&check("job"), &log);
    let error = job.targets[0].error.as_deref().expect("target error");
    assert!(
        error.contains("test result: FAILED. 0 passed; 1 failed"),
        "suffix cap must preserve the final test summary:\n{error}"
    );
    assert!(
        error.contains("tests::big"),
        "suffix cap must preserve the failing test name:\n{error}"
    );
}

struct EscapedWithBuildRecord;
#[async_trait::async_trait]
impl CiLogReader for EscapedWithBuildRecord {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        Ok(concat!(
            "\u{1b}_bk;t=1792517979290\u{07}\u{1b}[33mWARNING:\u{1b}[0m Remote execution unavailable (retrying locally)\r\n",
            "\u{1b}_bk;t=1792517979291\u{07}\u{1b}[31mFAIL:\u{1b}[0m //pkg:unit_test (Exit 101)\r\n",
            "\u{1b}_bk;t=1792517979292\u{07}assertion failed\r\n",
        )
        .into())
    }
    async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
        self.read_log_tail(id, 100).await
    }
    async fn read_build_record(&self) -> anyhow::Result<Option<crate::BuildkiteBuild>> {
        Ok(Some(crate::BuildkiteBuild {
            commit: String::new(),
            number: 42,
            jobs: vec![crate::BuildkiteJob {
                id: "job".into(),
                name: Some("Bazel build and test".into()),
                agent_name: Some("ci-host".into()),
                outcome: crate::JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(1),
                    signal_reason: None,
                },
                ..Default::default()
            }],
            ..Default::default()
        }))
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test]
async fn collector_cleans_escaped_log_before_classifying_with_build_record() {
    fn reader(_: CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(EscapedWithBuildRecord)
    }
    let detail = collect_failure_detail(&[check("job")], reader).await;
    let parsed = FailureDetail::from_json(&detail.json).unwrap();
    assert_eq!(
        parsed.jobs[0].context.infrastructure, None,
        "cleaned escaped WARNING/FAIL log must not misclassify as infrastructure: {:?}",
        parsed.jobs[0].context.infrastructure
    );
}

struct FailedLogWithBuildRecord;
#[async_trait::async_trait]
impl CiLogReader for FailedLogWithBuildRecord {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        anyhow::bail!("bk job log returned HTTP 500")
    }
    async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
        self.read_log_tail(id, 100).await
    }
    async fn read_host(&self, _: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
        Ok((Some("rascal-2".into()), Some("linux".into())))
    }
    async fn read_build_record(&self) -> anyhow::Result<Option<crate::BuildkiteBuild>> {
        Ok(Some(crate::BuildkiteBuild {
            commit: String::new(),
            number: 42,
            jobs: vec![crate::BuildkiteJob {
                id: "job".into(),
                name: Some("Bazel build and test".into()),
                agent_name: Some("rascal-2".into()),
                started_at: Some("2026-12-06T10:00:00Z".into()),
                finished_at: Some("2026-12-06T10:01:00Z".into()),
                outcome: crate::JobOutcome {
                    state: "failed".into(),
                    exit_status: Some(-1),
                    signal_reason: Some("agent_stop".into()),
                },
                ..Default::default()
            }],
            ..Default::default()
        }))
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test]
async fn failed_log_fetch_still_enriches_host_timestamps_and_structured_outcome() {
    fn reader(_: CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailedLogWithBuildRecord)
    }
    let detail = collect_failure_detail(&[check("job")], reader).await;
    let parsed = FailureDetail::from_json(&detail.json).unwrap();
    assert!(!parsed.ok);
    let job = &parsed.jobs[0];
    assert_eq!(job.name, "Bazel build and test");
    assert_eq!(job.agent.as_deref(), Some("rascal-2"));
    assert_eq!(job.os.as_deref(), Some("linux"));
    assert_eq!(job.context.started_at.as_deref(), Some("2026-12-06T10:00:00Z"));
    assert_eq!(job.context.finished_at.as_deref(), Some("2026-12-06T10:01:00Z"));
    assert!(
        job.context
            .infrastructure
            .as_deref()
            .is_some_and(|s| s.contains("agent_lost")),
        "expected structured agent_stop classification: {:?}",
        job.context.infrastructure
    );
    assert!(job.context.fetch_error.is_some());
}

struct HangingHistoryReader;
#[async_trait::async_trait]
impl CiLogReader for HangingHistoryReader {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        Ok(COMPILE_LOG.into())
    }
    async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
        self.read_log_tail(id, 100).await
    }
    async fn list_recent_failed_jobs(&self) -> anyhow::Result<Vec<crate::RecentFailedJob>> {
        std::future::pending().await
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test(start_paused = true)]
async fn slow_target_history_scan_keeps_already_collected_jobs() {
    fn reader(_: CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(HangingHistoryReader)
    }
    let detail = collect_failure_detail(&[check("job")], reader).await;
    let parsed = FailureDetail::from_json(&detail.json).unwrap();
    assert!(parsed.ok);
    assert_eq!(parsed.jobs.len(), 1);
    assert_eq!(parsed.jobs[0].targets[0].label, "//pkg:lib");
    assert_eq!(parsed.target_history, Some(TargetHistoryStatus::Unavailable));
}

#[test]
fn mixed_test_and_build_failure_keeps_compile_diagnostic_for_unowned_target() {
    let log = "\
FAIL: //pkg:unit_test (Exit 101)
==================== Test output for //pkg:unit_test:
running 2 tests
test tests::saves_record ... FAILED
thread 'tests::saves_record' panicked at pkg/lib.rs:42:9:
assertion `left == right` failed
  left: 1
 right: 2
failures:
    tests::saves_record
test result: FAILED. 1 passed; 1 failed
================================================================================
ERROR: /build/repo/pkg/BUILD.bazel:10:1: Compiling Rust rlib failed (Exit 1)
error[E0308]: mismatched types
  --> pkg/broken.rs:8:5
   | expected u32, found &str
//pkg:unit_test FAILED in 0.2s
//pkg:broken FAILED TO BUILD
";
    let log = format!("{log}{}", "ordinary output\n".repeat(60));
    let log = log.as_str();
    let excerpt = crate::brief_log_excerpt(&[("mixed job".to_owned(), log.to_owned())]);
    assert!(excerpt.contains("error[E0308]: mismatched types"), "{excerpt}");
    assert!(excerpt.contains("tests::saves_record"), "{excerpt}");
    let job = parse_job(&check("job"), log);
    assert_eq!(job.targets.len(), 2);
    assert_eq!(job.targets[0].label, "//pkg:unit_test");
    assert!(job.targets[0].error.as_deref().unwrap().contains("tests::saves_record"));
    assert_eq!(job.targets[1].label, "//pkg:broken");
    assert_eq!(job.targets[1].error, None);
    let tail = job.log_tail.as_deref().expect("unowned target gets job tail");
    assert!(tail.contains("error[E0308]: mismatched types"), "{tail}");
    assert!(!tail.contains("tests::saves_record"), "{tail}");

    let rendered = brief(log);
    let broken_section = rendered
        .split("`//pkg:broken`")
        .nth(1)
        .expect("rendered brief contains //pkg:broken");
    assert!(
        broken_section.contains("error[E0308]: mismatched types"),
        "{broken_section}"
    );
    assert!(!broken_section.contains("tests::saves_record"), "{broken_section}");
}
