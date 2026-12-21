use super::*;

fn review() -> FetcherBackedRepairReview {
    FetcherBackedRepairReview {
        inner: boss_engine_merge_intent_review::LiveRepairReview::new().with_lockfile_verification_enabled(|| false),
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
            auto_review_bounce: false,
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
                auto_review_bounce: false,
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
        auto_review_bounce: false,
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
    assert!(popover.next_step.unwrap().contains("rebased PR"));
    assert!(!popover.detail.contains("automatic fix"));
    capture_fixture(&f, "main-snapshot-flag-off");
}
