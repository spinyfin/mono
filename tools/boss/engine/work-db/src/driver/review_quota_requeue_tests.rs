use super::*;

fn solo(db: &WorkDb, product: &str, number: i64) -> (ReviewBatch, WorkExecution) {
    // Keep this fixture on assigned-driver parking to exercise readmission.
    db.set_metadata("review_current_pair_fallback", "false").unwrap();
    db.set_light_review_agy_fallback(false).unwrap();
    let root = create_test_chore_manual(db, product, format!("review recovery {number}"));
    let mut input = review_batch_input(&root.id);
    input.pr_number = number;
    input.pr_url = format!("https://github.com/example/repo/pull/{number}");
    input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, mut executions } = db
        .create_pre_merge_review_batch_for_pool(input, "example/repo", 4)
        .unwrap()
    else {
        panic!("expected batch");
    };
    (batch, executions.remove(0))
}

fn exhaust_claude(db: &WorkDb) {
    let observed = now();
    db.record_quota_snapshot(
        &driver_quota_snapshot("claude", observed, Some(observed + 86400)),
        observed,
    )
    .unwrap();
}

#[test]
fn recovered_batches_wait_for_capacity_without_stale_quota_deadlines() {
    let (_dir, db) = open_db();
    let db = db.with_review_pool_size(4);
    let product = create_test_product(&db);
    exhaust_claude(&db);
    let batches: Vec<_> = (1..=5).map(|number| solo(&db, &product.id, number)).collect();
    assert!(batches.iter().all(|(batch, _)| {
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_until
            .is_some()
    }));

    db.set_review_quota_hold(false).unwrap();
    let (waiting, execution) = batches
        .iter()
        .find(|(batch, _)| {
            db.review_batch(&batch.id)
                .unwrap()
                .unwrap()
                .quota_parked_reason
                .is_some()
        })
        .unwrap();
    let waiting = db.review_batch(&waiting.id).unwrap().unwrap();
    assert_eq!(waiting.quota_parked_until, None);
    assert_eq!(
        crate::review_batch_quota::parked_wait_code(waiting.quota_parked_reason.as_deref().unwrap()),
        "review_reservation"
    );
    let loaded = db.get_execution(&execution.id).unwrap();
    assert_eq!(loaded.dispatch_not_before, None);
    assert_eq!(loaded.dispatch_wait_reason.as_deref(), Some("review_reservation"));
    assert_eq!(
        db.get_task_runtime(&loaded.work_item_id)
            .unwrap()
            .dispatch_wait_reason
            .as_deref(),
        Some("review_reservation")
    );
    assert!(
        db.list_unexplained_dispatch_waits()
            .unwrap()
            .iter()
            .all(|wait| wait.execution.as_ref().is_none_or(|found| found.id != execution.id))
    );
    assert_eq!(db.review_pool_reserved_units().unwrap().0, 4);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_wait_reason='unclassified' WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
    let (finished, _) = batches.iter().find(|(batch, _)| batch.id != waiting.id).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status='completed' WHERE id=?1",
            [&finished.id],
        )
        .unwrap();
    assert_eq!(db.reconcile_review_batches_for_quota().unwrap().readmitted, 1);
    assert_eq!(db.review_batch(&waiting.id).unwrap().unwrap().quota_parked_reason, None);
    assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_wait_reason, None);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn running_member_clears_stale_batch_park() {
    let (_dir, db) = open_db();
    let db = db.with_review_pool_size(4);
    let product = create_test_product(&db);
    let (batch, execution) = solo(&db, &product.id, 1);
    exhaust_claude(&db);
    // A replacement member can already be in flight when reconciliation sees
    // the park left by an earlier member. Do not alter that live execution.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', started_at='1' WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status='running' WHERE execution_id=?1",
            [&execution.id],
        )
        .unwrap();
    let running = db.get_execution(&execution.id).unwrap();
    db.set_review_quota_hold(false).unwrap();
    let current = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(current.quota_parked_reason, None);
    assert_eq!(current.quota_parked_until, None);
    let current_execution = db.get_execution(&execution.id).unwrap();
    assert_eq!(current_execution.status, running.status);
    assert_eq!(current_execution.started_at, running.started_at);
    assert_eq!(current_execution.dispatch_not_before, None);
    assert_eq!(current_execution.dispatch_wait_reason, None);
    db.set_review_quota_hold(true).unwrap();
    assert_eq!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_reason, None);
}

#[test]
fn reviewer_and_supervisor_reenter_ready_queue_on_flag_change_or_quota_recovery() {
    for supervisor in [false, true] {
        for recover_quota in [false, true] {
            let (_dir, db) = open_db();
            // Exercise assigned-driver holds through the legacy-policy kill switch.
            db.set_metadata("review_current_pair_fallback", "false").unwrap();
            let product = create_test_product(&db);
            let root = create_test_chore_manual(&db, &product.id, "review toggle");
            let ReviewBatchDispatch::Created { batch, .. } = db
                .create_pre_merge_review_batch(review_batch_input(&root.id), "example/repo")
                .unwrap()
            else {
                panic!("expected batch");
            };
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE pr_review_batch_members SET status='reported' WHERE batch_id=?1 AND (?2 OR role != 'claude_reviewer')",
                params![batch.id, supervisor],
            ).unwrap();
            conn.execute(
                "UPDATE work_executions SET status='completed' WHERE id IN
                 (SELECT execution_id FROM pr_review_batch_members WHERE batch_id=?1 AND status='reported')",
                [&batch.id],
            )
            .unwrap();
            drop(conn);
            if supervisor {
                assert_eq!(
                    db.try_advance_review_batch_quorum(&batch.id).unwrap(),
                    ReviewBatchQuorumOutcome::SupervisorDispatched
                );
            }
            let member = db
                .review_batch_members(&batch.id)
                .unwrap()
                .into_iter()
                .find(|member| member.status == boss_protocol::ReviewBatchMemberStatus::Pending)
                .unwrap();
            let id = member.execution_id.as_deref().unwrap();
            exhaust_claude(&db);
            assert!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until.unwrap() > now());
            assert!(
                !db.list_ready_executions()
                    .unwrap()
                    .iter()
                    .any(|execution| execution.id == id)
            );
            if recover_quota {
                let observed = now() + 1;
                let mut snapshot = driver_quota_snapshot("claude", observed, Some(observed + 86400));
                let boss_protocol::DriverQuotaOutcome::Reading(reading) = &mut snapshot.entries[0].outcome else {
                    unreachable!()
                };
                reading.windows[0].used_percent = 20.0;
                db.record_quota_snapshot(&snapshot, observed).unwrap();
            } else {
                db.set_review_quota_hold(false).unwrap();
            }
            assert_eq!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_reason, None);
            assert_eq!(db.get_execution(id).unwrap().dispatch_not_before, None);
            assert!(
                db.list_ready_executions()
                    .unwrap()
                    .iter()
                    .any(|execution| execution.id == id)
            );
            assert_eq!(db.claim_execution_for_dispatch(id).unwrap(), DispatchClaimOutcome::Won);
            db.check_provider_before_launch(id, "claude").unwrap();
            if !recover_quota {
                db.set_review_quota_hold(true).unwrap();
                assert!(
                    db.check_provider_before_launch(id, "claude")
                        .unwrap_err()
                        .is::<DriverAllocationWait>()
                );
            }
        }
    }
}

#[test]
fn explicit_reevaluation_keeps_active_refusals_and_unrelated_backoff() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let (batch, execution) = solo(&db, &product.id, 1);
    exhaust_claude(&db);
    db.reevaluate_review_batch_for_pool(&batch.id, 4).unwrap();
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_some()
    );
    db.set_review_quota_hold(false).unwrap();
    let deadline = (now() + 3600).to_string();
    db.connect().unwrap().execute(
        "UPDATE work_executions SET dispatch_not_before=?2, dispatch_not_before_source='failure_backoff' WHERE id=?1",
        params![execution.id, deadline],
    ).unwrap();
    db.reevaluate_review_batch_for_pool(&batch.id, 4).unwrap();
    assert_eq!(
        db.get_execution(&execution.id).unwrap().dispatch_not_before,
        Some(deadline)
    );
    db.record_review_driver_refusal_and_park(
        &execution.id,
        "claude",
        &boss_engine_driver::HardDriverRefusal {
            reason: "credits exhausted".into(),
            reset_epoch_s: Some(now() + 600),
        },
        now(),
    )
    .unwrap();
    db.reevaluate_review_batch_for_pool(&batch.id, 4).unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .unwrap()
            .contains("quota exhausted")
    );
}
