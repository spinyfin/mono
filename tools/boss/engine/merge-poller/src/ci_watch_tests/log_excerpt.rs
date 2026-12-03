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
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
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
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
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
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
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

struct FailingEnrichment {
    hang: bool,
}

#[async_trait::async_trait]
impl CiLogReader for FailingEnrichment {
    async fn read_log_tail(&self, _: &str, _: usize) -> anyhow::Result<String> {
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok("FAIL: //foo:bar\nassertion failed".into())
    }
    async fn read_log_full(&self, id: &str) -> anyhow::Result<String> {
        self.read_log_tail(id, 100).await
    }
    async fn read_host(&self, _: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
        anyhow::bail!("host lookup failed")
    }
    async fn retrigger(&self, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }
    fn worker_cli_invocation_hint(&self, _: &str) -> String {
        String::new()
    }
}

#[tokio::test]
async fn enrichment_failures_persist_fallback_and_still_mint_revision() {
    fn host_failure(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailingEnrichment { hang: false })
    }
    fn hanging(_: crate::CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(FailingEnrichment { hang: true })
    }
    for (factory, reason) in [
        (
            host_failure as crate::ci_log_reader::CiLogReaderFactory,
            "host_fetch_failed",
        ),
        (hanging as crate::ci_log_reader::CiLogReaderFactory, "gather_timeout"),
    ] {
        ci_log_reader_hooks::set_factory(Some(factory));
        let dir = tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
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
        if reason == "host_fetch_failed" {
            assert!(attempt.log_excerpt.as_deref().unwrap().contains("assertion failed"));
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
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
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
