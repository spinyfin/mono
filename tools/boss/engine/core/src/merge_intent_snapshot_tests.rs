use super::*;

struct WorkspaceSnapshot {
    result: std::sync::Mutex<Result<String, boss_engine_merge_intent_review::SourceError>>,
    calls: AtomicUsize,
}

fn latest_wait(f: &DeltaReviewScene) -> String {
    f.db.connect().unwrap().query_row(
        "SELECT reason_code FROM task_status_audit WHERE work_item_id = ?1 AND property = 'merge_intent' AND json_extract(new_value, '$.event') = 'deferred' ORDER BY id DESC LIMIT 1",
        [&f.candidate.work_item_id], |row| row.get(0),
    ).unwrap()
}

#[async_trait::async_trait]
impl boss_engine_merge_intent_review::MainSnapshotSource for WorkspaceSnapshot {
    async fn snapshot(
        &self,
        request: &boss_engine_merge_intent_review::SnapshotRequest<'_>,
    ) -> Result<String, boss_engine_merge_intent_review::SourceError> {
        assert_eq!((request.base, request.head), ("base-old", "base-new"));
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn permanent_snapshot_failure_holds_the_same_request_without_retries_or_delta_review() {
    use boss_engine_merge_intent_review::SourceError;
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let original = f.standing().unwrap();
    let source = Arc::new(WorkspaceSnapshot {
        result: std::sync::Mutex::new(Err(SourceError::Fetch("503 Service Unavailable".into()))),
        calls: AtomicUsize::new(0),
    });
    let mut review = review();
    review.inner = review
        .inner
        .with_workspace_snapshots_enabled(|| true)
        .with_main_snapshot_source(source.clone());
    let dispatcher = StubDeltaReviewDispatcher::new("base-new");
    settle(&f, &review, &dispatcher).await;
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some("waiting_for_main_snapshot")
    );
    assert_eq!(latest_wait(&f), "waiting_for_main_snapshot");
    let card = ending_card(&f);
    let popover = card.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.summary, "Merge: checking rebase");
    assert!(popover.detail.contains("503"));
    let blocking = card.merge_blocking_state.unwrap();
    assert_eq!(blocking.badge_label, "Checking rebase");
    assert_eq!(blocking.next_actor.as_deref(), Some("boss"));
    assert!(blocking.status_line.contains("503"));
    capture_fixture(&f, "workspace-snapshot-retrying");
    *source.result.lock().unwrap() = Err(SourceError::Incomplete("invalid or truncated unified patch".into()));
    retry_due(&f);
    settle(&f, &review, &dispatcher).await;
    let held = f.standing().unwrap();
    assert_eq!(held.id, original.id);
    assert_eq!(held.approved_head_sha, original.approved_head_sha);
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert!(
        held.detail
            .as_deref()
            .unwrap()
            .contains("Can't verify rebase equivalence")
    );
    assert!(
        !f.db
            .is_merge_intent_recoverable_diff_check_hold(&held, Some(FIXED))
            .unwrap()
    );
    assert_eq!(f.open_decision_chores().len(), 1);
    let card = ending_card(&f);
    assert_eq!(card.status, boss_protocol::TaskStatus::InReview);
    let popover = card.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.summary, "Merge: can't verify rebase equivalence");
    assert!(popover.detail.contains("confirm or decline"));
    assert!(!popover.detail.contains("request the merge again"));
    assert!(
        card.merge_blocking_state
            .unwrap()
            .status_line
            .contains("Can't verify rebase equivalence")
    );
    capture_fixture(&f, "workspace-snapshot-unverifiable");
    for _ in 0..5 {
        retry_due(&f);
        settle(&f, &review, &dispatcher).await;
    }
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    assert_eq!(latest_wait(&f), "cannot_verify_rebase_equivalence");
    assert!(f.github.merges().is_empty());
    assert!(dispatcher.dispatched().is_empty());
}

#[tokio::test]
async fn workspace_snapshot_recovers_and_continues_the_original_request() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let source = Arc::new(WorkspaceSnapshot {
        result: std::sync::Mutex::new(Err(boss_engine_merge_intent_review::SourceError::Fetch("503".into()))),
        calls: AtomicUsize::new(0),
    });
    let mut review = review();
    review.inner = review
        .inner
        .with_workspace_snapshots_enabled(|| true)
        .with_main_snapshot_source(source.clone());
    let dispatcher = StubDeltaReviewDispatcher::new("base-new");
    settle(&f, &review, &dispatcher).await;
    *source.result.lock().unwrap() = Ok("diff --git a/src/feature.rs b/src/feature.rs\n--- a/src/feature.rs\n+++ b/src/feature.rs\n@@ -1 +1 @@\n-a\n+b\n".into());
    retry_due(&f);
    settle(&f, &review, &dispatcher).await;
    assert_eq!(f.github.merges(), [FIXED]);
    assert!(f.open_decision_chores().is_empty());
    assert_ne!(
        f.standing().unwrap().reason.as_deref(),
        Some("waiting_for_main_snapshot")
    );
}

#[tokio::test]
async fn pr_comparison_failure_still_dispatches_delta_review_with_workspace_snapshots_enabled() {
    use boss_engine_merge_intent_review::SourceError;
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let mut review = review();
    review.inner = review.inner.with_workspace_snapshots_enabled(|| true);
    *review.fetcher.prerequisite_failure.lock().unwrap() = Some((
        Prerequisite::After,
        SourceError::Incomplete("PR comparison reached GitHub's 300-file cap".into()),
    ));
    let dispatcher = StubDeltaReviewDispatcher::new("base-new");
    settle(&f, &review, &dispatcher).await;
    assert_eq!(
        dispatcher.dispatched(),
        [FIXED],
        "PR comparison failures without an outstanding main check must still dispatch delta AI review"
    );
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert!(f.open_decision_chores().is_empty());
}

#[tokio::test]
async fn stale_waiting_for_main_snapshot_reason_clears_after_head_moves() {
    use boss_engine_merge_intent_review::SourceError;
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let source = Arc::new(WorkspaceSnapshot {
        result: std::sync::Mutex::new(Err(SourceError::Fetch("503 Service Unavailable".into()))),
        calls: AtomicUsize::new(0),
    });
    let mut review = review();
    review.inner = review
        .inner
        .with_workspace_snapshots_enabled(|| true)
        .with_main_snapshot_source(source.clone());
    let dispatcher = StubDeltaReviewDispatcher::new("base-new");
    settle(&f, &review, &dispatcher).await;
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some("waiting_for_main_snapshot")
    );

    // Push a second repaired head H2, then let H2 verify cleanly.
    const SECOND_FIXED: &str = "cccccccccccccccccccccccccccccccccccccccc";
    let ci =
        f.db.insert_ci_remediation(
            boss_work_db::CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(&f.candidate.work_item_id)
                .pr_url(PR)
                .pr_number(4652)
                .head_branch("fix")
                .head_sha_at_trigger(FIXED)
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[\"test\"]")
                .failure_kind("ci_failure")
                .before_commit_sha(FIXED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_ci_remediation_succeeded(&ci.id, Some(SECOND_FIXED)).unwrap();
    f.probe_with_prior_review(SECOND_FIXED, "success");
    review.fetcher.repaired_head = SECOND_FIXED.into();
    *source.result.lock().unwrap() = Ok(
        "diff --git a/src/feature.rs b/src/feature.rs\n--- a/src/feature.rs\n+++ b/src/feature.rs\n@@ -1 +1 @@\n-a\n+b\n"
            .into(),
    );

    settle(&f, &review, &dispatcher).await;
    assert_eq!(f.github.merges(), [SECOND_FIXED]);
    let standing = f.standing().unwrap();
    assert_eq!(standing.decided_head_sha.as_deref(), Some(SECOND_FIXED));
    assert_eq!(standing.reason, None);
    let card = ending_card(&f);
    assert!(
        card.merge_blocking_state
            .as_ref()
            .is_none_or(|state| state.badge_label != "Checking rebase"),
        "card must not keep Checking rebase after head moves and verifies: {:?}",
        card.merge_blocking_state
    );
}

fn review() -> FetcherBackedRepairReview {
    FetcherBackedRepairReview {
        inner: boss_engine_merge_intent_review::LiveRepairReview::new()
            .with_workspace_snapshots_enabled(|| false)
            .with_lockfile_verification_enabled(|| false),
        fetcher: FailingMainFetcher {
            repaired_head: FIXED.into(),
            recovered: std::sync::atomic::AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            prerequisite_failure: Default::default(),
        },
    }
}

async fn settle(f: &DeltaReviewScene, review: &FetcherBackedRepairReview, dispatcher: &StubDeltaReviewDispatcher) {
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        review,
        Some(dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: true,
            delta_ai_review: true,
            keep_minor_review_fix: false,
            review_wakeup: false,
        },
    )
    .await
    .unwrap();
}

fn retry_due(f: &DeltaReviewScene) {
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 10000",
            [],
        )
        .unwrap();
}

fn capture_fixture(f: &DeltaReviewScene, name: &str) {
    if let Ok(directory) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        std::fs::write(
            std::path::Path::new(&directory).join(format!("{name}.json")),
            serde_json::to_vec_pretty(&serde_json::json!({"task": ending_card(f)})).unwrap(),
        )
        .unwrap();
    }
}

fn record_rebase_instead_of_ci_fix(f: &DeltaReviewScene) {
    f.db.connect()
        .unwrap()
        .execute("DELETE FROM ci_remediations", [])
        .unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(&f.candidate.work_item_id)
                .pr_url(PR)
                .pr_number(4652)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-new")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
        .unwrap();
}

#[tokio::test]
async fn missing_snapshot_retries_past_review_limit_then_merges_rebase_or_fix_under_same_request() {
    for rebase in [false, true] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        if rebase {
            record_rebase_instead_of_ci_fix(&f);
        }
        let requested = f.standing().unwrap();
        let review = review();
        let dispatcher = StubDeltaReviewDispatcher::new("base-new");
        for attempt in 1..=5 {
            settle(&f, &review, &dispatcher).await;
            let standing = f
                .standing()
                .expect("missing infrastructure evidence cannot end the request");
            assert_eq!(standing.id, requested.id);
            assert_eq!(standing.approved_head_sha.as_deref(), Some(APPROVED));
            assert!(standing.detail.unwrap().contains("503 Service Unavailable"));
            assert!(f.github.merges().is_empty());
            assert!(
                dispatcher.dispatched().is_empty(),
                "delta review cannot replace missing main evidence"
            );
            assert!(f.open_decision_chores().is_empty());
            if rebase && attempt == 1 {
                capture_fixture(&f, "main-snapshot-retrying");
            }
            assert_eq!(review.fetcher.calls.load(Ordering::SeqCst), attempt);
            settle(&f, &review, &dispatcher).await;
            assert_eq!(
                review.fetcher.calls.load(Ordering::SeqCst),
                attempt,
                "backoff must suppress repeated probes"
            );
            retry_due(&f);
        }
        // A complete main snapshot, with the relevant file beyond the capped
        // JSON prefix, proves which approved hunk main absorbed.
        review.fetcher.recovered.store(true, Ordering::SeqCst);
        settle(&f, &review, &dispatcher).await;
        assert_eq!(f.github.merges(), [FIXED]);
        let standing = f.standing().unwrap();
        assert_eq!(standing.id, requested.id);
        assert_eq!(standing.decided_head_sha.as_deref(), Some(FIXED));
        assert!(f.open_decision_chores().is_empty());
        assert!(dispatcher.dispatched().is_empty());
        if rebase {
            capture_fixture(&f, "main-snapshot-recovered");
        }
    }
}

#[tokio::test]
async fn prerequisite_failures_keep_the_main_check_outstanding() {
    use boss_engine_merge_intent_review::SourceError;
    let errors = [
        SourceError::Fetch("502 Bad Gateway".into()),
        SourceError::Incomplete("HTTP 404: Not Found".into()),
        SourceError::Incomplete("invalid or truncated unified patch".into()),
    ];
    for (delta_ai_review, error) in [true, false]
        .into_iter()
        .flat_map(|d| errors.iter().map(move |e| (d, e)))
    {
        for failing in [Prerequisite::Metadata, Prerequisite::Before, Prerequisite::After] {
            let f = DeltaReviewScene::new(APPROVED, FIXED);
            let requested = f.standing().unwrap();
            let review = review();
            let dispatcher = StubDeltaReviewDispatcher::new("base-new");
            let options = SettleOptions {
                auto_review_bounce: true,
                repair_return_to_ready: true,
                delta_ai_review,
                keep_minor_review_fix: false,
                review_wakeup: false,
            };
            let settle = async || {
                settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
                    .await
                    .unwrap();
                retry_due(&f);
            };
            settle().await;
            *review.fetcher.prerequisite_failure.lock().unwrap() = Some((failing, error.clone()));
            for _ in 0..5 {
                settle().await;
                let standing = f.standing().expect("the request must survive the outage");
                assert_eq!(standing.id, requested.id);
                let detail = standing.detail.unwrap();
                assert!(detail.contains("cannot yet check the rebase against main"), "{detail}");
                assert!(detail.contains(&error.to_string()), "{detail}");
                assert!(f.github.merges().is_empty());
                assert!(dispatcher.dispatched().is_empty());
                assert!(f.open_decision_chores().is_empty());
            }
            if delta_ai_review
                && matches!(failing, Prerequisite::After)
                && error.to_string() == "invalid or truncated unified patch"
            {
                capture_fixture(&f, "legacy-snapshot-unverifiable");
            }
            *review.fetcher.prerequisite_failure.lock().unwrap() = None;
            review.fetcher.recovered.store(true, Ordering::SeqCst);
            settle().await;
            assert_eq!(f.github.merges(), [FIXED]);
            assert_eq!(f.standing().unwrap().id, requested.id);
            assert!(dispatcher.dispatched().is_empty());
            assert!(f.open_decision_chores().is_empty());
        }
    }
}

/// Misses the main snapshot once, then loads it and fails at the model.
struct ModelDownAfterSnapshot(AtomicUsize);

#[async_trait::async_trait]
impl RepairReview for ModelDownAfterSnapshot {
    fn main_snapshot_recovery_enabled(&self) -> bool {
        true
    }
    async fn assess(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Decision::AwaitingMainSnapshot("503 Service Unavailable".into()));
        }
        Err(boss_engine_merge_intent_review::TransientFailure(
            "model overloaded".into(),
        ))
    }
}

#[tokio::test]
async fn model_failures_after_the_snapshot_loads_get_the_ordinary_allowance() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = ModelDownAfterSnapshot(AtomicUsize::new(0));
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        delta_ai_review: false,
        keep_minor_review_fix: false,
        review_wakeup: false,
    };
    let settle = async || {
        settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, None, options)
            .await
            .unwrap();
        retry_due(&f);
    };
    settle().await;
    for _ in 0..2 {
        settle().await;
        let detail = f.standing().unwrap().detail.unwrap();
        assert!(detail.contains("repair review temporarily unavailable"), "{detail}");
        assert!(f.open_decision_chores().is_empty());
    }
    settle().await;
    assert_eq!(f.open_decision_chores().len(), 1);
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn disabling_recovery_during_backoff_restores_missing_snapshot_handback() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = enabled.clone();
    let mut review = review();
    review.inner = review
        .inner
        .with_main_snapshot_recovery_enabled(move || flag.load(Ordering::SeqCst));
    let dispatcher = StubDeltaReviewDispatcher::new("base-new");
    for _ in 0..5 {
        settle(&f, &review, &dispatcher).await;
        retry_due(&f);
    }
    enabled.store(false, Ordering::SeqCst);
    settle(&f, &review, &dispatcher).await;
    assert!(f.standing().is_none());
    assert_eq!(
        ending_card(&f)
            .merge_popover_status
            .unwrap()
            .ended_request
            .unwrap()
            .reason,
        boss_protocol::MergeRequestEndReason::MissingMainSnapshot
    );
    assert!(f.github.merges().is_empty());
    let popover = ending_card(&f).merge_popover_status.unwrap();
    assert_eq!(popover.next_step.as_deref(), Some("Waiting on you."));
    assert!(popover.detail.contains("rebased changes"));
    assert!(!popover.detail.contains("automatic fix"));
    capture_fixture(&f, "main-snapshot-flag-off");
}
