//! Buildkite log regression cases, with repository paths and names anonymized.
use super::*;
use crate::CiProvider;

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

fn parse(log: &str) -> JobDetail {
    parse_job(&check("job"), log)
}

/// Every target error and the job tail, i.e. all the log text a parsed job keeps.
fn kept_text(job: &JobDetail) -> String {
    job.targets
        .iter()
        .filter_map(|target| target.error.as_deref())
        .chain(job.log_tail.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn compile_error_keeps_target_and_first_diagnostic_before_long_footer() {
    let job = parse(&format!("{COMPILE_LOG}{}", "uploading artifact\n".repeat(200)));
    assert_eq!(job.targets[0].label, "//pkg:lib");
    assert_eq!(job.context.build_number.as_deref(), Some("42"));
    let error = job.targets[0].error.as_deref().expect("target error");
    assert!(error.contains("error[E0308]"), "{error}");
    assert!(error.contains("expected u32"), "{error}");
}

#[test]
fn failed_test_retains_name_assertion_and_test_log_tail() {
    let job = parse(TEST_LOG);
    assert_eq!(job.targets[0].label, "//pkg:unit_test");
    let error = job.targets[0].error.as_deref().expect("target error");
    for expected in ["tests::saves_record", "left: 1", "1 passed; 1 failed"] {
        assert!(error.contains(expected), "missing {expected}: {error}");
    }
    let long = TEST_LOG.replace("failures:", &format!("{}failures:", "test output\n".repeat(100)));
    let text = kept_text(&parse(&long));
    assert!(text.contains("left: 1"), "{text}");
    assert!(text.contains("1 passed; 1 failed"), "{text}");
}

#[test]
fn disk_full_uses_shared_infrastructure_classifier() {
    let classification = parse(DISK_FULL_LOG).context.infrastructure.expect("classified");
    assert!(classification.contains("disk_full"), "{classification}");
    assert!(classification.contains("No space left on device"), "{classification}");
    assert_eq!(parse(COMPILE_LOG).context.infrastructure, None);
    let mixed = format!("{DISK_FULL_LOG}error[E0308]: mismatched types\n");
    assert_eq!(parse(&mixed).context.infrastructure, None);
}

#[test]
fn legacy_snapshot_is_still_readable_without_new_metadata() {
    let json = r#"{"ok":true,"jobs":[{"name":"ci","conclusion":"FAILURE","url":"url","provider":"buildkite"}]}"#;
    let detail = FailureDetail::from_json(json).expect("legacy row");
    assert_eq!(detail.jobs[0].name, "ci");
    assert_eq!(detail.jobs[0].context, JobContext::default());
}

#[path = "failure_detail_recorded_logs.rs"]
mod recorded;

#[test]
fn recorded_buildkite_logs_retain_the_decisive_failures() {
    let compile = parse(recorded::COMPILE);
    assert!(
        compile
            .targets
            .iter()
            .any(|t| t.label == "//tools/boss/engine/work-db:work_db_test")
    );
    assert!(kept_text(&compile).contains("error[E0308]"));
    let test = parse(recorded::TEST);
    assert!(
        test.targets
            .iter()
            .any(|t| t.label == "//tools/boss/engine/app:app_test")
    );
    let text = kept_text(&test);
    assert!(text.contains("an_answer_that_launches_work_is_not_queued_behind_a_slow_cube_lease"));
    assert!(text.contains("212 passed; 1 failed"));
    let disk = parse(recorded::DISK_FULL).context.infrastructure.expect("classified");
    assert!(disk.contains("disk_full"), "{disk}");
    assert!(disk.contains("No space left on device"), "{disk}");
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

#[test]
fn escaped_log_is_cleaned_before_infrastructure_classification() {
    let job = parse(concat!(
        "\u{1b}_bk;t=1792517979290\u{07}\u{1b}[33mWARNING:\u{1b}[0m Remote execution unavailable (retrying locally)\r\n",
        "\u{1b}_bk;t=1792517979291\u{07}\u{1b}[31mFAIL:\u{1b}[0m //pkg:unit_test (Exit 101)\r\n",
        "\u{1b}_bk;t=1792517979292\u{07}assertion failed\r\n",
    ));
    assert_eq!(
        job.context.infrastructure, None,
        "cleaned escaped WARNING/FAIL log must not misclassify as infrastructure"
    );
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
}
