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
