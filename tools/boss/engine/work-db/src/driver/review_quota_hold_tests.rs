use super::*;
use boss_protocol::{ReviewBatchMemberRole, ReviewProfile};

fn exhaust(db: &WorkDb, driver: &str) -> i64 {
    let observed = now();
    let reset = observed + 46 * 3600;
    assert!(
        db.record_quota_snapshot(&driver_quota_snapshot(driver, observed, Some(reset)), observed)
            .unwrap()
    );
    reset
}

fn assert_held(db: &WorkDb, id: &str, driver: &str, reset: i64) {
    assert_eq!(
        db.claim_execution_for_dispatch(id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    let error = db.check_provider_before_launch(id, driver).unwrap_err();
    assert_eq!(
        error.downcast_ref::<DriverAllocationWait>().unwrap().until_epoch_s,
        reset
    );
    let execution = db.get_execution(id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert!(execution.started_at.is_none());
    let reason = execution.dispatch_wait_reason.unwrap();
    assert!(reason.contains(driver), "{reason}");
    assert_eq!(reason, format!("Waiting for {driver} quota reset"));
    assert_eq!(
        execution.dispatch_not_before.as_deref(),
        Some(reset.to_string().as_str())
    );
}

fn assert_card_quota_wait(db: &WorkDb, root: &str, reset: i64) {
    let runtime = db.get_task_runtime(root).unwrap();
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("driver_quota"));
    let label = runtime.dispatch_wait_label.unwrap();
    assert!(label.contains("claude"), "{label}");
    assert!(
        !label.contains(&boss_engine_utils::iso8601::format_epoch_iso8601(reset)),
        "{label}"
    );
    assert_eq!(runtime.dispatch_not_before.as_deref(), Some(reset.to_string().as_str()));
}

fn mark_card_in_review(db: &WorkDb, root: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status='in_review', pr_url='https://github.com/example/repo/pull/42',
         pr_head_sha='head-sha' WHERE id=?1",
            [root],
        )
        .unwrap();
}

#[test]
fn every_review_tier_holds_claude_and_keeps_codex_claimable() {
    for profile in [ReviewProfile::Light, ReviewProfile::Standard, ReviewProfile::Deep] {
        for quota_before_creation in [false, true] {
            let (_dir, db) = open_db();
            // Exercise assigned-driver holds through the legacy-policy kill switch.
            db.set_metadata("review_current_pair_fallback", "false").unwrap();
            let product = create_test_product(&db);
            let root = create_test_chore_manual(&db, &product.id, "review quota tiers");
            mark_card_in_review(&db, &root.id);
            let reset_before = quota_before_creation.then(|| exhaust(&db, "claude"));
            let mut input = review_batch_input(&root.id);
            input.classification.profile = profile;
            let ReviewBatchDispatch::Created { batch, .. } =
                db.create_pre_merge_review_batch(input, "example/repo").unwrap()
            else {
                panic!("expected batch");
            };
            let reset = reset_before.unwrap_or_else(|| exhaust(&db, "claude"));
            let members = db.review_batch_members(&batch.id).unwrap();
            let claude = members
                .iter()
                .find(|member| member.requested_driver == "claude")
                .unwrap();
            if profile == ReviewProfile::Deep {
                assert_eq!(claude.resolved_model, "opus");
            }
            let id = claude.execution_id.as_deref().unwrap();
            assert_held(&db, id, "claude", reset);
            let decision = db.get_execution_driver_decision(id).unwrap().unwrap();
            assert_eq!(decision.reason, "allocation_wait");
            let codex = members
                .iter()
                .find(|member| member.requested_driver == "codex")
                .unwrap();
            assert_eq!(
                db.claim_execution_for_dispatch(codex.execution_id.as_deref().unwrap())
                    .unwrap(),
                DispatchClaimOutcome::Won
            );
            let runtime = db.get_task_runtime(&root.id).unwrap();
            assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("dispatching"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status='running' WHERE id=?1",
                    [codex.execution_id.as_deref().unwrap()],
                )
                .unwrap();
            let runtime = db.get_task_runtime(&root.id).unwrap();
            assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("review_batch"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status='completed' WHERE id=?1",
                    [codex.execution_id.as_deref().unwrap()],
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE pr_review_batch_members SET status='reported' WHERE id=?1",
                    [&codex.id],
                )
                .unwrap();
            db.reconcile_review_batches_for_quota().unwrap();
            assert_card_quota_wait(&db, &root.id, reset);
        }
    }
}

#[test]
fn solo_rereview_parks_with_reset_and_runtime_kill_switch_releases_it() {
    let (_dir, db) = open_db();
    // Exercise assigned-driver holds through the legacy-policy kill switch.
    db.set_metadata("review_current_pair_fallback", "false").unwrap();
    db.set_light_review_agy_fallback(false).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "solo review quota");
    mark_card_in_review(&db, &root.id);
    let mut input = review_batch_input(&root.id);
    input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } =
        db.create_pre_merge_review_batch(input, "example/repo").unwrap()
    else {
        panic!("expected solo batch");
    };
    assert_eq!(executions.len(), 1);
    let reset = exhaust(&db, "claude");
    assert_held(&db, &executions[0].id, "claude", reset);
    let parked = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(parked.quota_parked_until, Some(reset));
    assert!(
        parked
            .quota_parked_reason
            .unwrap()
            .contains("quota reset or retry pending")
    );
    assert_card_quota_wait(&db, &root.id, reset);
    db.set_review_quota_hold(false).unwrap();
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&executions[0].id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(&executions[0].id, "claude").unwrap();
    db.set_review_quota_hold(true).unwrap();
    assert!(
        db.check_provider_before_launch(&executions[0].id, "claude")
            .unwrap_err()
            .is::<DriverAllocationWait>()
    );
}

#[test]
fn supervisor_and_deep_post_merge_reviews_wait_on_weekly_quota() {
    let (_dir, db) = open_db();
    // Exercise assigned-driver holds through the legacy-policy kill switch.
    db.set_metadata("review_current_pair_fallback", "false").unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "supervisor quota");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(review_batch_input(&root.id), "example/repo")
        .unwrap()
    else {
        panic!("expected batch");
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status='reported' WHERE batch_id=?1",
            [&batch.id],
        )
        .unwrap();
    exhaust(&db, "claude");
    assert_eq!(
        db.try_advance_review_batch_quorum(&batch.id).unwrap(),
        ReviewBatchQuorumOutcome::SupervisorDispatched
    );
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    let reset = db.list_driver_exhaustion().unwrap()["claude"].until_epoch_s;
    assert_held(&db, supervisor.execution_id.as_deref().unwrap(), "claude", reset);

    let post_root = create_test_chore_manual(&db, &product.id, "deep post merge quota");
    let mut input = review_batch_input(&post_root.id);
    input.phase = boss_protocol::ReviewBatchPhase::PostMerge;
    input.classification.profile = ReviewProfile::Deep;
    input.merge_sha = Some(input.target_sha.clone());
    input.pr_number = 43;
    input.pr_url = "https://github.com/example/repo/pull/43".into();
    let ReviewBatchDispatch::Created { batch, .. } = db.create_post_merge_review_batch(input, "example/repo").unwrap()
    else {
        panic!("expected post merge batch");
    };
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_eq!(member.resolved_model, "opus");
    assert_held(&db, member.execution_id.as_deref().unwrap(), "claude", reset);
    db.set_review_quota_hold(false).unwrap();
    for execution_id in [
        supervisor.execution_id.as_deref().unwrap(),
        member.execution_id.as_deref().unwrap(),
    ] {
        assert!(
            db.list_ready_executions()
                .unwrap()
                .iter()
                .any(|execution| execution.id == execution_id)
        );
        assert_eq!(
            db.claim_execution_for_dispatch(execution_id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.check_provider_before_launch(execution_id, "claude").unwrap();
    }
    assert_eq!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_reason, None);
}

#[test]
fn legacy_pool_review_and_synthetic_guide_cannot_fall_through_quota_holds() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "legacy quota review");
    db.update_work_item(
        &root.id,
        boss_protocol::WorkItemPatch {
            driver: Some("codex".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let reset = exhaust(&db, "claude");
    assert_held(&db, &review.id, "claude", reset);
    let guide = db
        .create_pr_review_guide_execution("quota-comparison", "example/repo")
        .unwrap();
    let reset = exhaust(&db, "codex");
    assert_held(&db, &guide.id, "codex", reset);
    assert!(
        db.refresh_execution_driver_decision(&guide.id)
            .unwrap_err()
            .is::<DriverAllocationWait>()
    );
    db.reconcile_review_batches_for_quota().unwrap();
    assert_held(&db, &guide.id, "codex", reset);
    db.set_review_quota_hold(false).unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&guide.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn quota_reset_readmits_reviews_without_renewing_the_hold() {
    let (_dir, db) = open_db();
    // Exercise assigned-driver holds through the legacy-policy kill switch.
    db.set_metadata("review_current_pair_fallback", "false").unwrap();
    db.set_light_review_agy_fallback(false).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "review after reset");
    let mut input = review_batch_input(&root.id);
    input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } =
        db.create_pre_merge_review_batch(input, "example/repo").unwrap()
    else {
        panic!("expected solo batch");
    };
    let reset = exhaust(&db, "claude");
    assert_held(&db, &executions[0].id, "claude", reset);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE metadata SET value=json_set(value, '$.claude.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
    assert_eq!(db.reconcile_review_batches_for_quota().unwrap().readmitted, 1);
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&executions[0].id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(&executions[0].id, "claude").unwrap();
    assert_eq!(
        db.list_driver_exhaustion().unwrap()["claude"]
            .probe_execution_id
            .as_deref(),
        None
    );
    assert_eq!(
        available_drivers_for_review_pool(&db.connect().unwrap(), &["claude"], None)
            .unwrap()
            .available,
        vec!["claude"]
    );
}

#[test]
fn last_attempt_orphans_remain_reapable_during_snapshot_exhaustion() {
    for post_merge in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore_manual(&db, &product.id, "last reviewer attempt");
        let mut input = review_batch_input(&root.id);
        let dispatch = if post_merge {
            input.phase = boss_protocol::ReviewBatchPhase::PostMerge;
            input.merge_sha = Some(input.target_sha.clone());
            db.create_post_merge_review_batch(input, "example/repo")
        } else {
            db.create_pre_merge_review_batch(input, "example/repo")
        }
        .unwrap();
        let ReviewBatchDispatch::Created { batch, .. } = dispatch else {
            panic!("expected batch");
        };
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status='completed' WHERE id IN
             (SELECT execution_id FROM pr_review_batch_members WHERE batch_id=?1)",
            [&batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status='reported' WHERE batch_id=?1",
            [&batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status='running', attempt=2
             WHERE batch_id=?1 AND requested_driver='claude'",
            [&batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status='orphaned' WHERE id IN
             (SELECT execution_id FROM pr_review_batch_members WHERE batch_id=?1
              AND requested_driver='claude')",
            [&batch.id],
        )
        .unwrap();
        drop(conn);
        exhaust(&db, "claude");
        db.reconcile_review_batches_for_quota().unwrap();
        assert!(
            db.review_batch(&batch.id)
                .unwrap()
                .unwrap()
                .quota_parked_reason
                .is_none()
        );
        assert!(db.list_dead_review_batch_member_candidates().unwrap().is_empty());
        assert!(
            db.list_dead_post_merge_review_batch_member_candidates()
                .unwrap()
                .is_empty()
        );
        db.connect()
            .unwrap()
            .execute("UPDATE pr_review_batches SET updated_at='1' WHERE id=?1", [&batch.id])
            .unwrap();
        assert_eq!(db.reap_inert_review_batches(0).unwrap(), vec![batch.id]);
    }
}

#[path = "light_review_fallback_tests.rs"]
mod light_review_fallback_tests;
