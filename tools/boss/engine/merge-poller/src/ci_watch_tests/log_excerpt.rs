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
        "control mint keeps the explicit ungathered snapshot: {detail}"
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
        "control mint must not gather detailed evidence: {detail}"
    );

    ci_log_reader_hooks::reset();
}

#[tokio::test]
async fn injected_factory_parses_bazel_targets_into_failure_detail() {
    fn bazel_reader(_provider: crate::ci_log_reader::CiProvider, _target_url: &str) -> Box<dyn CiLogReader> {
        Box::new(FixedContentLogReader::new(
            "Agent: bk-agent-7\nRunner OS: macos\nFAIL: //tools/boss/engine/core:memory_budget_test (Exit 1)\nassertion failed: rss < budget\n",
        ))
    }
    ci_log_reader_hooks::set_factory(Some(bazel_reader));

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9003";
    let (product, chore) = make_in_review(&db, "C-log-bazel", pr);
    let pub_ = Arc::new(TreatedPublisher);

    let flipped = on_ci_failure_detected(
        &db,
        pub_.as_ref(),
        &fix_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, "head-log-3"),
        &one_failure(),
    )
    .await;
    assert!(flipped);

    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("pending attempt");
    let detail = attempt.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("\"ok\":true"), "{detail}");
    assert!(detail.contains("memory_budget_test"), "{detail}");
    assert!(
        detail.contains("\"target_history\":\"unavailable\""),
        "mint persists an explicit history marker: {detail}"
    );
    assert!(
        attempt.log_excerpt.as_deref().is_some_and(|t| t.contains("FAIL:")),
        "control excerpt stays the 100-line tail of the same log: {:?}",
        attempt.log_excerpt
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

/// Publisher with the failing-test-lines kill switch set.
struct FailingTestLinesPublisher(bool);

#[async_trait::async_trait]
impl boss_execution_contracts::ExecutionPublisher for FailingTestLinesPublisher {
    async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
    async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
    async fn publish_frontend_event_on_product(&self, _: &str, _: boss_protocol::FrontendEvent) {}
    fn feature_flag_enabled(&self, flag: &str) -> bool {
        self.0 && flag == boss_feature_flags::CI_FIX_FAILING_TEST_LINES_FLAG
    }
}

async fn excerpt_for_buried_failure(flag_on: bool, pr: &str) -> String {
    ci_log_reader_hooks::set_factory(Some(buried_failure_reader));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (product, chore) = make_in_review(&db, "C-log-buried", pr);

    on_ci_failure_detected(
        &db,
        &FailingTestLinesPublisher(flag_on),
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
    let excerpt = excerpt_for_buried_failure(true, "https://github.com/foo/bar/pull/9004").await;

    assert!(
        excerpt.contains("error: -[ShardTests.BoardTests testMovesCard] : XCTAssertEqual failed"),
        "{excerpt}"
    );
}

#[tokio::test]
async fn kill_switch_off_restores_the_log_tail_excerpt() {
    let excerpt = excerpt_for_buried_failure(false, "https://github.com/foo/bar/pull/9005").await;

    assert_eq!(excerpt.lines().count(), 100, "{excerpt}");
    assert!(!excerpt.contains("testMovesCard"), "{excerpt}");
}

struct TreatedPublisher;

#[async_trait::async_trait]
impl boss_execution_contracts::ExecutionPublisher for TreatedPublisher {
    async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
    async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
    async fn publish_frontend_event_on_product(&self, _: &str, _: boss_protocol::FrontendEvent) {}
    fn experiment_treated(&self, key: &str, root: &str) -> bool {
        assert_eq!(key, "ci_fix_detailed_brief");
        assert!(!root.is_empty());
        true
    }
}

enum EnrichmentMode {
    LogFetchError,
    HostError,
    HangInHost,
    SlowLog,
}

struct FailingEnrichment {
    mode: EnrichmentMode,
    full_reads: Option<&'static std::sync::atomic::AtomicUsize>,
    tail_reads: Option<&'static std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl CiLogReader for FailingEnrichment {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        if let Some(counter) = self.tail_reads {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        match self.mode {
            EnrichmentMode::LogFetchError => anyhow::bail!("log fetch failed"),
            EnrichmentMode::SlowLog => {
                tokio::time::sleep(std::time::Duration::from_secs(46)).await;
                Ok("FAIL: //foo:bar\nassertion failed".into())
            }
            EnrichmentMode::HostError | EnrichmentMode::HangInHost => Ok("FAIL: //foo:bar\nassertion failed".into()),
        }
    }
    async fn read_log_full(&self, _: &str) -> anyhow::Result<String> {
        if let Some(counter) = self.full_reads {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        match self.mode {
            EnrichmentMode::LogFetchError => anyhow::bail!("log fetch failed"),
            EnrichmentMode::SlowLog => {
                tokio::time::sleep(std::time::Duration::from_secs(46)).await;
                Ok("FAIL: //foo:bar\nassertion failed".into())
            }
            EnrichmentMode::HostError | EnrichmentMode::HangInHost => Ok("FAIL: //foo:bar\nassertion failed".into()),
        }
    }
    async fn read_host(&self, _: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
        match self.mode {
            EnrichmentMode::HangInHost => {
                std::future::pending::<()>().await;
                unreachable!()
            }
            EnrichmentMode::LogFetchError | EnrichmentMode::HostError | EnrichmentMode::SlowLog => {
                anyhow::bail!("host lookup failed")
            }
        }
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test(start_paused = true)]
async fn enrichment_failures_persist_fallback_and_still_mint_revision() {
    fn fetch_failure(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailingEnrichment {
            mode: EnrichmentMode::LogFetchError,
            full_reads: None,
            tail_reads: None,
        })
    }
    fn hanging_after_log(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailingEnrichment {
            mode: EnrichmentMode::HangInHost,
            full_reads: None,
            tail_reads: None,
        })
    }
    fn slow_first_log(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailingEnrichment {
            mode: EnrichmentMode::SlowLog,
            full_reads: None,
            tail_reads: None,
        })
    }
    for (factory, reason) in [
        (
            fetch_failure as crate::ci_log_reader::CiLogReaderFactory,
            "partial_fetch_failed",
        ),
        (
            slow_first_log as crate::ci_log_reader::CiLogReaderFactory,
            "gather_timeout",
        ),
        (
            hanging_after_log as crate::ci_log_reader::CiLogReaderFactory,
            "gather_timeout",
        ),
    ] {
        ci_log_reader_hooks::set_factory(Some(factory));
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/9004";
        let (product, chore) = make_in_review(&db, "enrichment-failure", pr);
        assert!(
            on_ci_failure_detected(
                &db,
                &TreatedPublisher,
                &fix_checker(),
                &candidate(&product, &chore, pr),
                &probe(pr, "failure-head"),
                &one_failure()
            )
            .await
        );
        let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
        assert!(attempt.revision_task_id.is_some());
        let detail =
            crate::ci_log_reader::FailureDetail::from_json(attempt.failure_detail.as_deref().unwrap()).unwrap();
        assert!(!detail.ok);
        assert_eq!(detail.reason.as_deref(), Some(reason));
        if reason == "gather_timeout" {
            assert!(
                attempt.log_excerpt.as_deref().unwrap().contains("assertion failed"),
                "timeout after log fetch must still preserve the control excerpt"
            );
        }
        assert!(
            db.set_ci_remediation_failure_detail(&attempt.id, r#"{"ok":true}"#)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.get_ci_remediation(&attempt.id).unwrap().unwrap().failure_detail,
            attempt.failure_detail
        );
        ci_log_reader_hooks::reset();
    }
}

#[tokio::test]
async fn treated_path_fetches_failing_log_once_and_degrades_missing_host_metadata() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static FULL_READS: AtomicUsize = AtomicUsize::new(0);
    static TAIL_READS: AtomicUsize = AtomicUsize::new(0);
    FULL_READS.store(0, Ordering::SeqCst);
    TAIL_READS.store(0, Ordering::SeqCst);

    fn counting_host_failure(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailingEnrichment {
            mode: EnrichmentMode::HostError,
            full_reads: Some(&FULL_READS),
            tail_reads: Some(&TAIL_READS),
        })
    }

    ci_log_reader_hooks::set_factory(Some(counting_host_failure));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9006";
    let (product, chore) = make_in_review(&db, "single-fetch-host-degrade", pr);
    assert!(
        on_ci_failure_detected(
            &db,
            &TreatedPublisher,
            &fix_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, "single-fetch-head"),
            &one_failure()
        )
        .await
    );
    let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    assert_eq!(
        FULL_READS.load(Ordering::SeqCst),
        1,
        "treated path must fetch the failing log once"
    );
    assert_eq!(
        TAIL_READS.load(Ordering::SeqCst),
        0,
        "treated path must derive control excerpt from the single full fetch"
    );
    assert!(
        attempt
            .log_excerpt
            .as_deref()
            .is_some_and(|t| t.contains("assertion failed")),
        "control excerpt must be stored from first_full_log: {:?}",
        attempt.log_excerpt
    );
    let detail = crate::ci_log_reader::FailureDetail::from_json(attempt.failure_detail.as_deref().unwrap()).unwrap();
    assert!(detail.ok, "host metadata error must degrade per job: {detail:?}");
    assert_eq!(detail.jobs[0].agent, None);
    assert_eq!(detail.jobs[0].os, None);
    ci_log_reader_hooks::reset();
}

#[tokio::test]
async fn launch_retry_cannot_overwrite_minted_target_history() {
    fn history_reader(_provider: crate::CiProvider, url: &str) -> Box<dyn CiLogReader> {
        if url.contains("/builds/8") {
            Box::new(FixedContentLogReader::new(
                "FAIL: //tools/boss/engine/core:memory_budget_test (Exit 1)\nassertion failed\n",
            ))
        } else {
            Box::new(
                FixedContentLogReader::new(
                    "Agent: bk-agent-7\nRunner OS: macos\nFAIL: //tools/boss/engine/core:memory_budget_test (Exit 1)\nassertion failed: rss < budget\n",
                )
                .with_history(vec![crate::ci_log_reader::RecentFailedJob {
                    url: "https://buildkite.com/org/pipe/builds/8#old".into(),
                    branch: "main".into(),
                    job_id: "old".into(),
                }]),
            )
        }
    }
    ci_log_reader_hooks::set_factory(Some(history_reader));
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/9005";
    let (product, chore) = make_in_review(&db, "C-log-history", pr);
    assert!(
        on_ci_failure_detected(
            &db,
            &TreatedPublisher,
            &fix_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, "head-log-5"),
            &one_failure()
        )
        .await
    );
    let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    let minted = attempt.failure_detail.clone().unwrap();
    assert!(minted.contains("\"target_history\":\"found\""), "{minted}");
    assert!(minted.contains("memory_budget_test"), "{minted}");
    assert!(minted.contains("\"branch\":\"main\""), "{minted}");
    assert!(
        db.set_ci_remediation_failure_detail(&attempt.id, r#"{"ok":false,"reason":"retry_refetch"}"#)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        db.get_ci_remediation(&attempt.id)
            .unwrap()
            .unwrap()
            .failure_detail
            .as_deref(),
        Some(minted.as_str())
    );
    ci_log_reader_hooks::reset();
}

#[tokio::test]
async fn lifecycle_flag_controls_log_excerpt_ordering() {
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

    for enabled in [true, false] {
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
            &FailingTestLinesPublisher(enabled),
            &checker,
            &candidate(&product, &chore, pr),
            &probe(pr, "head-log-6"),
            &one_failure(),
        )
        .await;
        assert!(flipped);

        assert_eq!(
            checker.seen_excerpt.lock().unwrap().as_ref().and_then(|e| e.as_deref()),
            enabled.then_some("ERROR: canned fixture failure at line 42"),
            "only the enabled lifecycle gathers the control excerpt before creation"
        );
        ci_log_reader_hooks::reset();
    }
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

struct HangingLog;

#[async_trait::async_trait]
impl CiLogReader for HangingLog {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        std::future::pending().await
    }
    async fn read_log_full(&self, _: &str) -> anyhow::Result<String> {
        std::future::pending().await
    }
    async fn read_host(&self, _: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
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
async fn cancelled_log_read_still_leaves_a_revision_for_the_attempt() {
    fn hanging(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(HangingLog)
    }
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

/// Keep the detailed experiment independently selectable while rolling back
/// the failing-test-lines feature and its revision lifecycle.
struct LegacyLifecyclePublisher(bool);

#[async_trait::async_trait]
impl boss_execution_contracts::ExecutionPublisher for LegacyLifecyclePublisher {
    async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
    async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
    async fn publish_frontend_event_on_product(&self, _: &str, _: boss_protocol::FrontendEvent) {}
    fn feature_flag_enabled(&self, _: &str) -> bool {
        false
    }
    fn experiment_treated(&self, _: &str, _: &str) -> bool {
        self.0
    }
}

#[tokio::test(start_paused = true)]
async fn flag_off_cancellation_preserves_legacy_creation_order() {
    fn hanging(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(HangingLog)
    }
    for detailed in [false, true] {
        ci_log_reader_hooks::set_factory(Some(hanging));
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/9011";
        let (product, chore) = make_in_review(&db, "legacy-cancellation", pr);
        let publisher = LegacyLifecyclePublisher(detailed);
        let checker = fix_checker();
        let candidate = candidate(&product, &chore, pr);
        let probe = probe(pr, "legacy-head");
        let failures = one_failure();
        let mut spawning = Box::pin(on_ci_failure_detected(
            &db, &publisher, &checker, &candidate, &probe, &failures,
        ));
        tokio::select! {
            biased;
            _ = &mut spawning => panic!("log read must remain pending"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
        }
        let before = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
        assert_eq!(
            before.revision_task_id.is_some(),
            !detailed,
            "legacy control creates before the tail read; detailed gathering creates afterward"
        );
        drop(spawning);
        let after = db.get_ci_remediation(&before.id).unwrap().unwrap();
        assert_eq!(
            after.revision_task_id, before.revision_task_id,
            "flag-off cancellation must not create a revision"
        );
        ci_log_reader_hooks::reset();
    }
}
