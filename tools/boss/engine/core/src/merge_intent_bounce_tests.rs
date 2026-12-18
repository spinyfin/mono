use super::*;
use boss_protocol::{CreateRevisionInput, MergeHeadBounceReason};

struct AncestryReview(MergeHeadBounceReason);

#[async_trait::async_trait]
impl RepairReview for AncestryReview {
    async fn classify_head_change(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<MergeHeadBounceReason, boss_engine_merge_intent_review::TransientFailure> {
        Ok(self.0)
    }

    async fn assess(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        Ok(Decision::Equivalent(
            "The automatic repair preserves the approved behavior.".into(),
        ))
    }
}

fn publish(f: &DeltaReviewScene, before: &str, after: &str) {
    let attempt =
        || {
            f.db.connect().unwrap().query_row(
        "SELECT id FROM ci_remediations WHERE head_sha_at_trigger = ?1 AND revision_task_id IS NULL LIMIT 1",
        [before], |row| row.get::<_, String>(0)).ok()
        };
    let attempt_id = attempt().unwrap_or_else(|| {
        f.complete_further_ci_repair(before, after);
        attempt().unwrap()
    });

    let revision =
        f.db.create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&f.candidate.work_item_id)
                .description("Repair required checks")
                .created_via(format!("ci-fix:{attempt_id}"))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    f.db.set_ci_remediation_revision_task_id(&attempt_id, &revision.id)
        .unwrap();
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute("UPDATE work_executions SET status = 'completed', started_at = unixepoch(), finished_at = unixepoch(), pr_head_before = ?2, pr_head_after = ?3, pr_url = ?4 WHERE id = ?1",
        rusqlite::params![execution.id, before, after, PR]).unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
    // Reproduce a publication the attempt record did not capture, while the
    // execution ledger retained the confirmed before/after SHAs.
    conn.execute("UPDATE ci_remediations SET head_sha_after = NULL", [])
        .unwrap();
    conn.execute("DELETE FROM pr_review_verdicts", []).unwrap();
}

fn options(enabled: bool) -> SettleOptions {
    SettleOptions {
        auto_review_bounce: enabled,
        delta_ai_review: true,
        ..Default::default()
    }
}

fn capture(f: &DeltaReviewScene, name: &str) {
    if let Ok(directory) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        std::fs::write(
            std::path::Path::new(&directory).join(format!("{name}.json")),
            serde_json::to_vec_pretty(&serde_json::json!({"task": ending_card(f), "caption": name})).unwrap(),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn merge_intent_bounce_reviews_rewrites_and_appends_then_merges_same_request() {
    for (name, reason) in [
        ("rewrite", MergeHeadBounceReason::ReviewedCommitsRewritten),
        ("appended", MergeHeadBounceReason::CommitsAppended),
    ] {
        let review = AncestryReview(reason);
        let before = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&before, APPROVED, FIXED);
        before.probe_with_prior_review(FIXED, "success");
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &before.db,
            &before.candidate,
            &before.github,
            &review,
            Some(&dispatcher),
            options(false),
        )
        .await
        .unwrap();
        assert_eq!(
            before.github.merges(),
            vec![FIXED],
            "flag off restores semantic comparison without a new review"
        );
        assert!(before.standing().unwrap().head_bounce.is_none());
        assert!(dispatcher.dispatched().is_empty());
        capture(&before, &format!("before-bounce-{name}"));

        let f = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&f, APPROVED, FIXED);
        let original = f.standing().unwrap();
        // Stale review must not prevent the engine from admitting its replacement.
        f.db.connect()
            .unwrap()
            .execute("DELETE FROM pr_review_verdicts", [])
            .unwrap();
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        let held = f.standing().unwrap();
        assert_eq!(held.id, original.id);
        assert_eq!(held.approved_head_sha, original.approved_head_sha);
        assert_eq!(held.head_bounce.as_ref().unwrap().reason, reason);
        assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW));
        assert_eq!(dispatcher.dispatched(), vec![FIXED]);
        assert!(f.github.merges().is_empty());
        assert!(f.open_decision_chores().is_empty());
        let card = ending_card(&f);
        let status = card.merge_popover_status.unwrap();
        assert_eq!(status.next_actor.as_deref(), Some("boss"));
        assert!(status.detail.contains(&APPROVED[..8]), "{status:?}");
        assert!(status.detail.contains(&FIXED[..8]));
        assert!(!status.detail.contains("Compare commits"));
        capture(&f, &format!("after-bounce-{name}"));
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        assert_eq!(
            dispatcher.dispatched(),
            vec![FIXED],
            "repeated probes reuse the admitted batch"
        );
        apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
        assert_eq!(f.standing().unwrap().id, original.id);
        assert_eq!(f.standing().unwrap().approved_head_sha.as_deref(), Some(FIXED));
        f.observe(FIXED, "success");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        assert_eq!(f.github.merges(), vec![FIXED]);
    }
}

#[tokio::test]
async fn merge_intent_bounce_unknown_changes_require_an_explicit_decision() {
    for enabled in [false, true] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        // A later engine repair cannot account for the unknown intervening head.
        publish(&f, REVISED, FIXED);
        f.probe_with_prior_review(FIXED, "success");
        if enabled {
            // An endpoint alone must not hide the unknown intervening change.
            f.db.connect()
                .unwrap()
                .execute("UPDATE ci_remediations SET head_sha_after = ?1", [FIXED])
                .unwrap();
        }
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
            Some(&dispatcher),
            options(enabled),
        )
        .await
        .unwrap();
        assert!(f.standing().is_none());
        assert!(dispatcher.dispatched().is_empty());
        assert!(f.github.merges().is_empty());
        let card = ending_card(&f);
        if enabled {
            assert_eq!(
                card.merge_intent.unwrap().head_bounce.unwrap().reason,
                MergeHeadBounceReason::HumanOrUnknownChanges
            );
            let status = card.merge_popover_status.unwrap();
            assert_eq!(status.next_actor.as_deref(), Some("human"));
            assert!(
                status
                    .detail
                    .contains("Decide whether these changes should be included")
            );
            assert!(status.detail.contains(&APPROVED[..8]), "{status:?}");
            assert!(status.detail.contains(&FIXED[..8]));
        }
        capture(
            &f,
            if enabled {
                "after-bounce-unknown"
            } else {
                "before-bounce-unknown"
            },
        );
    }
}

#[test]
fn merge_intent_bounce_requires_continuous_publication_evidence_and_current_head() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    assert!(!f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap());
    publish(&f, APPROVED, REVISED);
    assert!(!f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap());
    publish(&f, REVISED, FIXED);
    assert!(f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap());
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_baseline_absorbed = 1 WHERE pr_head_after = ?1",
            [FIXED],
        )
        .unwrap();
    assert!(
        !f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap(),
        "an outside push during the repair is not covered by that repair"
    );
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_baseline_absorbed = 0 WHERE pr_head_after = ?1",
            [FIXED],
        )
        .unwrap();
    let note = boss_protocol::MergeHeadBounce {
        approved_head: APPROVED.into(),
        current_head: FIXED.into(),
        reason: MergeHeadBounceReason::ReviewedCommitsRewritten,
    };
    f.observe(REVISED, "success");
    assert!(!f.db.record_merge_head_bounce(&intent.id, &note).unwrap());
    assert!(f.standing().unwrap().head_bounce.is_none());
}

#[tokio::test]
async fn merge_intent_bounce_live_kill_switch_defaults_on_and_restores_old_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    let flag = boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG;
    assert!(flags.is_enabled(flag));
    for enabled in [true, false] {
        flags.set(flag, enabled).unwrap();
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&f, APPROVED, FIXED);
        if !enabled {
            f.probe_with_prior_review(FIXED, "success");
        }
        let dispatcher = Arc::new(StubDeltaReviewDispatcher::new("base111"));
        let github = Arc::new(RecordingMergeExecutor::new());
        let host = crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)
            .with_merge_executor(github.clone())
            .with_merge_review(Arc::new(AncestryReview(
                MergeHeadBounceReason::ReviewedCommitsRewritten,
            )))
            .with_delta_review_dispatcher(dispatcher.clone())
            .with_feature_flags(flags.clone());
        host.resume_merge_after_conflict(&f.db, &NoopExecutionPublisher, &f.candidate)
            .await;
        assert!(f.standing().is_some());
        assert_eq!(
            github.merges(),
            if enabled { Vec::new() } else { vec![FIXED.to_owned()] }
        );
        assert_eq!(!dispatcher.dispatched().is_empty(), enabled);
    }
}

#[tokio::test]
async fn merge_intent_bounce_reviews_a_newer_automatic_publication_while_review_is_pending() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let original = f.standing().unwrap();
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    publish(&f, FIXED, REVISED);
    f.observe(REVISED, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(dispatcher.dispatched(), vec![FIXED, REVISED]);
    let held = f.standing().unwrap();
    assert_eq!(held.id, original.id);
    assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(held.head_bounce.unwrap().current_head, REVISED);
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn merge_intent_bounce_switch_controls_admission_retries_independently() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    reserve_review_pair(&f).await;
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let mut full_pool = StubDeltaReviewDispatcher::new("base111");
    full_pool.pool_size = 0;
    let enabled = SettleOptions {
        auto_review_bounce: true,
        delta_ai_review: false,
        ..Default::default()
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&full_pool), enabled)
        .await
        .unwrap();
    assert_eq!(full_pool.dispatched(), vec![FIXED]);
    let held = f.standing().unwrap();
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW),
        "{held:?}"
    );
    assert!(held.head_bounce.is_some());
    assert!(
        f.db.review_batch_for_target(&f.candidate.work_item_id, ReviewBatchPhase::PreMerge, FIXED)
            .unwrap()
            .is_none()
    );
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), enabled)
        .await
        .unwrap();
    assert_eq!(
        dispatcher.dispatched(),
        vec![FIXED],
        "intent: {:?}; status: {:?}",
        f.standing(),
        ending_card(&f).merge_popover_status
    );
    assert!(f.github.merges().is_empty());

    let off = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&off, APPROVED, FIXED);
    reserve_review_pair(&off).await;
    settle_with_delta_options(&off.db, &off.candidate, &off.github, &review, Some(&full_pool), enabled)
        .await
        .unwrap();
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &off.db,
        &off.candidate,
        &off.github,
        &review,
        Some(&dispatcher),
        options(false),
    )
    .await
    .unwrap();
    assert!(dispatcher.dispatched().is_empty());
    assert!(off.standing().is_none());
    assert!(off.github.merges().is_empty());
}

async fn reserve_review_pair(f: &DeltaReviewScene) {
    let other =
        f.db.create_chore(
            CreateChoreInput::builder()
                .product_id(&f.candidate.product_id)
                .name("Another review")
                .autostart(false)
                .build(),
        )
        .unwrap();
    f.db.update_work_item(
        &other.id,
        WorkItemPatch {
            pr_url: Some(PR.into()),
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut dispatcher = StubDeltaReviewDispatcher::new("base111");
    dispatcher.pool_size = 0;
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&f.db, &other.id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::Created { .. }
    ));
}
