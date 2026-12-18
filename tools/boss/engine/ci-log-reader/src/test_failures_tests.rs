use super::*;
use boss_github::{CiProvider, RequiredCheckFailure};

/// An XCTest shard whose one failing case is followed by passing cases and by
/// timing output a passing test printed, which ends the log.
fn xctest_shard_log() -> String {
    let runfiles = "/private/var/tmp/work/bazel-out/bin/tools/boss/app-macos/BossTestsShard1.runfiles/_main";
    let mut log = String::from(
        "FAIL: //tools/boss/app-macos:BossTestsShard1 (Exit 1) (see test.log)\n\
         ==================== Test output for //tools/boss/app-macos:BossTestsShard1:\n\
         Test Suite 'All tests' started at 2026-01-01 05:29:48.101.\n\
         Test Case '-[BossTestsShard1.BoardTests testMovesCard]' started.\n",
    );
    log.push_str(&format!(
        "{runfiles}/tools/boss/app-macos/Tests/BoardTests.swift:42: error: -[BossTestsShard1.BoardTests testMovesCard] : XCTAssertEqual failed: (\"2\") is not equal to (\"3\")\n\
         Test Case '-[BossTestsShard1.BoardTests testMovesCard]' failed (0.044 seconds).\n"
    ));
    for n in 0..200 {
        log.push_str(&format!(
            "Test Case '-[BossTestsShard1.OtherTests testCase{n}]' started.\n\
             CoreData: error: Unable to create token NSXPCConnection.\n\
             Test Case '-[BossTestsShard1.OtherTests testCase{n}]' passed (0.001 seconds).\n"
        ));
    }
    log.push_str(
        "Test Suite 'All tests' failed at 2026-01-01 05:30:13.272.\n\
         \t Executed 201 tests, with 1 failure (0 unexpected) in 25.134 (25.170) seconds\n",
    );
    for n in 0..120 {
        log.push_str(&format!("interleaved=true usage: 0.0{n} seconds\n"));
    }
    log.push_str(
        "LAZY_DONE_MEASUREMENT runs=20 rows=2700 before_apply_ms=26.509292 expanded_apply_ms=28.056666\n\
         ================================================================================\n",
    );
    log
}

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

fn select(log: &str) -> Option<String> {
    let lines: Vec<&str> = log.lines().collect();
    select_failing_tests(&lines, 24, 1_500)
}

const ASSERTION: &str = "tools/boss/app-macos/Tests/BoardTests.swift:42: error: -[BossTestsShard1.BoardTests testMovesCard] : XCTAssertEqual failed: (\"2\") is not equal to (\"3\")";

#[test]
fn target_error_names_the_failing_xctest_case_instead_of_the_output_tail() {
    let job = crate::failure_detail::parse_job(&check("buildkite/mono/mac-app-build"), &xctest_shard_log());

    let error = job.targets[0].error.as_deref().unwrap();
    assert!(error.contains(ASSERTION), "{error}");
    assert!(error.contains("Executed 201 tests, with 1 failure"), "{error}");
    assert!(!error.contains("LAZY_DONE_MEASUREMENT"), "{error}");
}

#[test]
fn brief_excerpt_names_the_failing_xctest_case() {
    let jobs = [("buildkite/mono/mac-app-build".to_owned(), xctest_shard_log())];

    let excerpt = brief_log_excerpt(&jobs);

    assert!(excerpt.starts_with(FAILING_TESTS_HEADING), "{excerpt}");
    assert!(excerpt.contains("[buildkite/mono/mac-app-build]"), "{excerpt}");
    assert!(
        excerpt.contains("FAIL: //tools/boss/app-macos:BossTestsShard1"),
        "{excerpt}"
    );
    assert!(excerpt.contains(ASSERTION), "{excerpt}");
}

#[test]
fn brief_excerpt_covers_every_failing_job() {
    let jobs = [
        ("lint".to_owned(), "error: unused import\n".to_owned()),
        ("mac".to_owned(), xctest_shard_log()),
    ];

    let excerpt = brief_log_excerpt(&jobs);

    assert!(excerpt.contains("[lint]"), "{excerpt}");
    assert!(excerpt.contains("error: unused import"), "{excerpt}");
    assert!(excerpt.contains(ASSERTION), "{excerpt}");
}

#[test]
fn log_without_failing_tests_keeps_the_plain_tail() {
    let log: String = (0..150).map(|n| format!("line {n}\n")).collect();

    assert_eq!(
        brief_log_excerpt(&[("build".to_owned(), log.clone())]),
        crate::control_excerpt(&log)
    );
    // A panic a passing test printed does not name a failing test.
    assert_eq!(select("thread 'x' panicked at src/lib.rs:1:2:\nexpected\n"), None);
}

#[test]
fn rust_failures_keep_the_panic_message_and_every_name() {
    let log = "\
running 3 tests
test tests::parses ... ok
test tests::sums ... FAILED
test tests::returns_err ... FAILED

failures:

---- tests::sums stdout ----
some captured logging
thread 'tests::sums' panicked at src/lib.rs:7:5:
assertion `left == right` failed
  left: 3
 right: 4
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- tests::returns_err stdout ----
Error: missing fixture


failures:
    tests::returns_err
    tests::sums

test result: FAILED. 1 passed; 2 failed; 0 ignored
";

    assert_eq!(
        select(log).unwrap(),
        "\
---- tests::sums stdout ----
thread 'tests::sums' panicked at src/lib.rs:7:5:
assertion `left == right` failed
  left: 3
 right: 4
---- tests::returns_err stdout ----
Error: missing fixture
test result: FAILED. 1 passed; 2 failed; 0 ignored"
    );
}

#[test]
fn swift_testing_issues_are_selected() {
    let log = "\
◇ Test run started.
✘ Test movesCard() recorded an issue at BoardTests.swift:12:5: Expectation failed: count == 3
↳ the card stayed put
✘ Test movesCard() failed after 0.001 seconds with 1 issue.
✔ Test other() passed after 0.001 seconds.
✘ Test run with 2 tests failed after 0.002 seconds with 1 issue.
";

    assert_eq!(
        select(log).unwrap(),
        "\
✘ Test movesCard() recorded an issue at BoardTests.swift:12:5: Expectation failed: count == 3
↳ the card stayed put"
    );
}

#[test]
fn a_crash_names_the_test_that_was_running() {
    let log = "\
Test Case '-[S.WindowTests testOpens]' started.
S/WindowTests.swift:174: Fatal error: Unexpectedly found nil
runner: line 41: 1859 Trace/BPT trap: 5
";

    let selected = select(log).unwrap();

    assert!(selected.contains("Fatal error: Unexpectedly found nil"), "{selected}");
    assert!(
        selected.contains("'-[S.WindowTests testOpens]' started but never finished"),
        "{selected}"
    );
}

#[test]
fn github_actions_column_prefixes_are_ignored() {
    let log = "build\tRun tests\t2026-01-01T00:00:00.0000000Z test tests::sums ... FAILED\n";

    assert_eq!(select(log).unwrap(), "test tests::sums ... FAILED");
}

#[test]
fn many_failures_name_each_test_before_repeating_messages() {
    let log: String = (0..6)
        .flat_map(|test| {
            (0..6).map(move |line| format!("Tests.swift:{line}: error: -[S.T test{test}] : XCTAssertTrue failed\n"))
        })
        .collect();

    let lines: Vec<&str> = log.lines().collect();
    let selected = select_failing_tests(&lines, 8, 1_500).unwrap();

    assert!(selected.lines().count() <= 8, "{selected}");
    for test in 0..6 {
        assert!(selected.contains(&format!("test{test}]")), "{selected}");
    }
    assert!(selected.contains("more failing-test lines omitted"), "{selected}");
}

#[test]
fn selection_respects_the_byte_budget() {
    let log: String = (0..50)
        .map(|n| format!("Tests.swift:1: error: -[S.T test{n}] : {}\n", "é".repeat(400)))
        .collect();

    assert!(select(&log).unwrap().len() <= 1_500);
}

#[test]
fn non_libtest_banner_neither_matches_nor_hides_later_failure() {
    let banner_only = "\
---- Running tests ----
----  stdout ----
---- stdout ----
all steps completed
";
    assert_eq!(select(banner_only), None);

    let with_later_failure = "\
---- Running tests ----
Tests.swift:12: error: -[S.BoardTests testMovesCard] : XCTAssertEqual failed: (\"2\") is not equal to (\"3\")
Test Case '-[S.BoardTests testMovesCard]' failed (0.010 seconds).
";
    let selected = select(with_later_failure).expect("later XCTest failure must still be selected");
    assert!(selected.contains("testMovesCard"), "{selected}");
    assert!(selected.contains("XCTAssertEqual failed"), "{selected}");
    assert!(!selected.contains("---- Running tests ----"), "{selected}");
}

#[test]
fn brief_excerpt_keeps_a_compile_error_beside_a_failing_test() {
    let mut log = String::from(
        "ERROR: /repo/lib/BUILD.bazel:1:1: compiling //lib:lib failed: (Exit 1)\n\
         error[E0308]: mismatched types\n --> lib/src/lib.rs:9:5\n",
    );
    log.push_str(&xctest_shard_log());
    let jobs = [("buildkite/mono/ci".to_owned(), log)];

    let excerpt = brief_log_excerpt(&jobs);

    assert!(excerpt.contains(ASSERTION), "{excerpt}");
    assert!(excerpt.contains("error[E0308]: mismatched types"), "{excerpt}");
}
