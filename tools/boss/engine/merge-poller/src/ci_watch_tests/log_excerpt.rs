//! Pre-spawn log-excerpt path: injectable `CiLogReaderFactory` must never
//! shell out to real `bk`/`gh` under unit tests, and a custom factory must
//! be able to store a concrete excerpt.

use super::helpers::*;
use crate::ci_log_reader::{CiLogReader, FixedContentLogReader};
use crate::ci_watch::ci_log_reader_hooks;

fn canned_reader_factory(_provider: crate::ci_log_reader::CiProvider, _target_url: &str) -> Box<dyn CiLogReader> {
    Box::new(FixedContentLogReader::new("ERROR: canned fixture failure at line 42\n"))
}

#[tokio::test]
async fn default_factory_is_noop_so_excerpt_stays_absent() {
    // Default under cfg(test) is noop_reader_for: even with a real-looking
    // Buildkite provider_job_id fixture, the pre-spawn fetch must not spawn
    // `bk` and must leave log_excerpt unset (best-effort failure is silent).
    ci_log_reader_hooks::reset();

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9001";
    let (product, chore) = make_in_review(&db, "C-log-noop", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-log-1"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("pending attempt");
    assert!(
        attempt.revision_task_id.is_some(),
        "revision must still spawn when log fetch is a no-op"
    );
    assert_eq!(
        attempt.log_excerpt, None,
        "default test factory must not store an excerpt (and must not shell out)"
    );
    let detail = attempt.failure_detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("\"ok\":false") && detail.contains("not_gathered_on_path"),
        "keeps the explicit ungathered snapshot: {detail}"
    );
}

#[tokio::test]
async fn injected_factory_stores_log_excerpt_on_attempt() {
    // A recording/canned factory proves the injection seam: production
    // still uses reader_for, but tests can supply a FixedContentLogReader
    // and observe the stored excerpt without any real CLI.
    ci_log_reader_hooks::set_factory(Some(canned_reader_factory));

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9002";
    let (product, chore) = make_in_review(&db, "C-log-inject", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-log-2"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("pending attempt");
    assert_eq!(
        attempt.log_excerpt.as_deref(),
        Some("ERROR: canned fixture failure at line 42"),
        "injected factory content must be stored on the remediation row"
    );
    let detail = attempt.failure_detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("not_gathered_on_path"),
        "must not gather detailed evidence: {detail}"
    );

    ci_log_reader_hooks::reset();
}

/// A shard log whose failing case is followed by more than 100 lines of output
/// from passing tests.
fn buried_failure_reader(_provider: crate::ci_log_reader::CiProvider, _target_url: &str) -> Box<dyn CiLogReader> {
    let mut log = String::from(
        "FAIL: //app:ShardTests (Exit 1)\n\
         Tests.swift:42: error: -[ShardTests.BoardTests testMovesCard] : XCTAssertEqual failed\n\
         Test Case '-[ShardTests.BoardTests testMovesCard]' failed (0.044 seconds).\n",
    );
    for n in 0..150 {
        log.push_str(&format!("LAZY_DONE_MEASUREMENT runs={n}\n"));
    }
    Box::new(FixedContentLogReader::new(log))
}

async fn excerpt_for_buried_failure(pr: &str) -> String {
    ci_log_reader_hooks::set_factory(Some(buried_failure_reader));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (product, chore) = make_in_review(&db, "C-log-buried", pr);

    on_ci_failure_detected(
        &db,
        &RecordingPublisher::default(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-log-buried"),
        &one_failure(),
    )
    .await;
    ci_log_reader_hooks::reset();

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("pending attempt");
    attempt.log_excerpt.expect("excerpt stored")
}

#[tokio::test]
async fn brief_excerpt_names_a_failing_test_buried_above_the_log_tail() {
    let excerpt = excerpt_for_buried_failure("https://github.com/foo/bar/pull/9004").await;

    assert!(
        excerpt.contains("error: -[ShardTests.BoardTests testMovesCard] : XCTAssertEqual failed"),
        "{excerpt}"
    );
}

#[tokio::test]
async fn log_excerpt_is_gathered_before_revision_creation() {
    // `create_revision` calls the checker while it holds the WorkDb connection,
    // so observe through a separate one.
    struct ObservingChecker {
        db_path: std::path::PathBuf,
        work_item_id: String,
        seen_excerpt: std::sync::Mutex<Option<Option<String>>>,
    }
    impl crate::work::PrStateChecker for ObservingChecker {
        fn check(&self, _pr_url: &str) -> anyhow::Result<crate::work::PrOpenState> {
            let excerpt: Option<String> = rusqlite::Connection::open(&self.db_path)?.query_row(
                "SELECT log_excerpt FROM ci_remediations WHERE work_item_id = ?1",
                [&self.work_item_id],
                |row| row.get(0),
            )?;
            *self.seen_excerpt.lock().unwrap() = Some(excerpt);
            Ok(crate::work::PrOpenState::Open)
        }
    }

    ci_log_reader_hooks::set_factory(Some(canned_reader_factory));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9006";
    let (product, chore) = make_in_review(&db, "C-log-order", pr);
    let checker = ObservingChecker {
        db_path: dir.path().join("boss.db"),
        work_item_id: chore.clone(),
        seen_excerpt: std::sync::Mutex::new(None),
    };

    let flipped = on_ci_failure_detected(
        &db,
        &RecordingPublisher::default(),
        &checker,
        &candidate(&product, &chore, pr),
        &probe(pr, "head-log-6"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    assert_eq!(
        checker.seen_excerpt.lock().unwrap().as_ref().and_then(|e| e.as_deref()),
        Some("ERROR: canned fixture failure at line 42"),
        "failing-test evidence is stored before create_revision commits the worker"
    );
    ci_log_reader_hooks::reset();
}

#[tokio::test]
async fn pre_populated_attempt_log_excerpt_is_not_overwritten() {
    ci_log_reader_hooks::set_factory(Some(canned_reader_factory));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9007";
    let (product, chore) = make_in_review(&db, "C-log-preserve", pr);
    let failures = one_failure();
    let mut attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.into(),
            pr_number: 9007,
            head_branch: "feat/preserve".into(),
            head_sha_at_trigger: "head-log-7".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: encode_failed_checks(&failures),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("insert attempt");
    let existing = "Failing test cases (selected from the full job log):\n[job-a]\ntest a ... FAILED";
    db.set_ci_remediation_log_excerpt(&attempt.id, existing).unwrap();
    attempt.log_excerpt = Some(existing.to_owned());

    maybe_spawn_ci_revision(
        &db,
        &RecordingPublisher::default(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &failures,
        &attempt,
        None,
    )
    .await
    .unwrap();

    let stored = db.get_ci_remediation(&attempt.id).unwrap().unwrap();
    assert_eq!(
        stored.log_excerpt.as_deref(),
        Some(existing),
        "maybe_spawn_ci_revision must keep an already-stored log_excerpt"
    );
    ci_log_reader_hooks::reset();
}

thread_local! {
    static FULL_READS: std::sync::atomic::AtomicUsize = const { std::sync::atomic::AtomicUsize::new(0) };
}

/// Fails the full-log read once for pre-dispatch triage, then hangs on the
/// full-log read used for the pre-spawn excerpt.
struct HangingLog;

#[async_trait::async_trait]
impl CiLogReader for HangingLog {
    /// Hangs on the excerpt read only. Pre-dispatch triage reads the longer
    /// tail first, and that read fails so the attempt still gets created.
    async fn read_log_tail(&self, _: &str, n_lines: usize) -> anyhow::Result<String> {
        if n_lines == crate::ci_log_reader::transient::LOG_TAIL_LINES {
            anyhow::bail!("no log for triage");
        }
        std::future::pending().await
    }
    async fn read_log_full(&self, _: &str) -> anyhow::Result<String> {
        if FULL_READS.with(|reads| reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) == 0 {
            anyhow::bail!("no full log")
        }
        std::future::pending().await
    }
    async fn read_host(&self, _: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
        Ok((None, None))
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test(start_paused = true)]
async fn cancelled_log_read_still_leaves_a_revision_for_the_attempt() {
    fn hanging(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(HangingLog)
    }
    FULL_READS.with(|reads| reads.store(0, std::sync::atomic::Ordering::SeqCst));
    ci_log_reader_hooks::set_factory(Some(hanging));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9010";
    let (product, chore) = make_in_review(&db, "cancelled-log-read", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let candidate = candidate(&product, &chore, pr);
    let probe = probe(pr, "cancelled-head");

    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(10),
        on_ci_failure_detected(&db, pub_.as_ref(), &fix_checker(), &candidate, &probe, &one_failure()),
    )
    .await;
    assert!(cancelled.is_err(), "the hanging log read must have been cancelled");

    // The next probe of the same head selects no new attempt, so the
    // cancelled one must already have its revision.
    on_ci_failure_detected(&db, pub_.as_ref(), &fix_checker(), &candidate, &probe, &one_failure()).await;
    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("attempt row");
    assert!(
        attempt.revision_task_id.is_some(),
        "cancelled spawn must not strand the attempt without a revision"
    );
    ci_log_reader_hooks::reset();
}
