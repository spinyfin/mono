use super::*;
use boss_protocol::{ReviewBatch, ReviewBatchMember, ReviewBatchStatus};

fn solo(db: &WorkDb) -> (String, ReviewBatch, ReviewBatchMember) {
    // This suite covers the legacy policy exposed by the kill switch.
    db.set_metadata("review_current_pair_fallback", "false").unwrap();
    // Runs with review_driver_recovery at its default (on): the solo fallback
    // must keep working alongside long-hold reassignment.
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, &product.id, "light quota fallback");
    mark_card_in_review(db, &root.id);
    let mut input = review_batch_input(&root.id);
    input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, .. } = db.create_pre_merge_review_batch(input, "example/repo").unwrap()
    else {
        panic!("expected solo batch");
    };
    let mut members = db.review_batch_members(&batch.id).unwrap();
    assert_eq!(members.len(), 1, "fallback must not create duplicate members");
    (root.id, batch, members.remove(0))
}

fn solo_defaults() -> boss_engine_effort::ReviewRoleDefaults {
    boss_engine_effort::review_role_defaults(boss_engine_effort::ReviewSpawnRole::Solo)
}

fn solo_effort() -> &'static str {
    solo_defaults()
        .fixed_effort
        .expect("solo role defines a fixed effort")
        .as_str()
}

fn solo_claude_model() -> &'static str {
    let registry = boss_engine_driver::DriverRegistry::default();
    let menu = &registry.get("claude").unwrap().descriptor().model_menu;
    (menu.review_model_for_tier)(
        solo_defaults()
            .model_tier
            .expect("solo role defines a review model tier"),
    )
}

fn assert_agy(member: &ReviewBatchMember) {
    let registry = boss_engine_driver::DriverRegistry::default();
    let menu = &registry.get("agy").unwrap().descriptor().model_menu;
    assert_eq!(member.requested_driver, "agy");
    assert_eq!(member.role, ReviewBatchMemberRole::AgyReviewer);
    assert_eq!(
        member.resolved_model,
        (menu.default_model_for_level)(boss_protocol::EffortLevel::Small)
    );
    assert_eq!(member.provider_effort, solo_effort());
}

#[test]
fn new_solo_uses_descriptor_light_model_and_claims_agy_during_claude_quota_hold() {
    let (_dir, db) = open_db();
    exhaust(&db, "claude");
    let (_root, batch, member) = solo(&db);
    assert_agy(&member);
    assert!(batch.quota_parked_reason.is_none());
    let id = member.execution_id.as_deref().unwrap();
    assert_eq!(
        db.get_execution_driver_decision(id).unwrap().unwrap().driver.as_deref(),
        Some("agy")
    );
    assert_eq!(db.claim_execution_for_dispatch(id).unwrap(), DispatchClaimOutcome::Won);
    db.check_provider_before_launch(id, "agy").unwrap();
}

#[test]
fn runtime_switch_reresolves_parked_member_in_place_and_can_restore_claude() {
    let (_dir, db) = open_db();
    db.set_light_review_agy_fallback(false).unwrap();
    exhaust(&db, "claude");
    let (root, batch, original) = solo(&db);
    assert_eq!(original.requested_driver, "claude");
    assert!(batch.quota_parked_reason.unwrap().contains("claude"));
    db.set_light_review_agy_fallback(true).unwrap();
    for _ in 0..2 {
        db.reconcile_review_batches_for_quota().unwrap();
        let members = db.review_batch_members(&batch.id).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].id, original.id);
        assert_eq!(members[0].execution_id, original.execution_id);
        assert_agy(&members[0]);
    }
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
    let runtime = db.get_task_runtime(&root).unwrap();
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("review_batch"));
    let label = runtime.dispatch_wait_label.unwrap();
    assert!(
        label.contains("agy") && label.contains("Claude quota fallback"),
        "{label}"
    );
    db.set_light_review_agy_fallback(false).unwrap();
    let restored = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_eq!(restored.id, original.id);
    assert_eq!(restored.requested_driver, "claude");
    assert_eq!(restored.resolved_model, solo_claude_model());
    assert_eq!(restored.provider_effort, solo_effort());
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .unwrap()
            .contains("claude")
    );
}

#[test]
fn unavailable_fallback_parks_with_both_driver_reasons_without_passing() {
    for credentials in [false, true] {
        let (_dir, db) = open_db();
        exhaust(&db, "claude");
        if credentials {
            db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable {
                driver: "agy".into(),
                reason: "login expired".into(),
            })
            .unwrap();
        } else {
            exhaust(&db, "agy");
        }
        let (root, batch, member) = solo(&db);
        assert_agy(&member);
        let reason = batch.quota_parked_reason.unwrap();
        assert!(reason.contains("claude:") && reason.contains("agy:"), "{reason}");
        if credentials {
            assert!(reason.contains("credentials unavailable"), "{reason}");
        }
        assert_eq!(batch.status, ReviewBatchStatus::Collecting);
        assert!(batch.final_verdict_proposal_id.is_none());
        assert_eq!(
            db.claim_execution_for_dispatch(member.execution_id.as_deref().unwrap())
                .unwrap(),
            DispatchClaimOutcome::Rejected
        );
        let label = db.get_task_runtime(&root).unwrap().dispatch_wait_label.unwrap();
        assert!(label.contains("claude") && label.contains("agy"), "{label}");
    }
}

#[test]
fn recovered_claude_gets_new_batches_but_claimed_fallback_keeps_its_driver() {
    let (_dir, db) = open_db();
    exhaust(&db, "claude");
    let (_, batch, member) = solo(&db);
    let id = member.execution_id.as_deref().unwrap();
    assert_eq!(db.claim_execution_for_dispatch(id).unwrap(), DispatchClaimOutcome::Won);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE metadata SET value=json_set(value, '$.claude.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
    db.set_light_review_agy_fallback(false).unwrap();
    db.refresh_execution_driver_decision(id).unwrap();
    assert_agy(&db.review_batch_members(&batch.id).unwrap().remove(0));
    db.set_light_review_agy_fallback(true).unwrap();
    let (_, _, recovered) = solo(&db);
    assert_eq!(recovered.requested_driver, "claude");
    assert_eq!(recovered.resolved_model, solo_claude_model());
    assert_eq!(recovered.provider_effort, solo_effort());
}

#[test]
fn retry_can_change_driver_without_duplicate_retry_and_agy_verdict_advances_solo() {
    let (_dir, db) = open_db();
    let (root, batch, first) = solo(&db);
    let id = first.execution_id.as_deref().unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='orphaned' WHERE id=?1", [id])
        .unwrap();
    exhaust(&db, "claude");
    let crate::review_batches::RetryDeadReviewBatchMember::Retried(retry) =
        db.retry_dead_review_batch_member(id).unwrap()
    else {
        panic!("expected retry");
    };
    // This batch was parked for the orphan; recovery must re-resolve its retry.
    db.reconcile_review_batches_for_quota().unwrap();
    let members = db.review_batch_members(&batch.id).unwrap();
    let member = members
        .iter()
        .find(|member| member.execution_id.as_deref() == Some(&retry.id))
        .unwrap();
    assert_agy(member);
    assert_eq!(member.attempt, 2);
    assert!(matches!(
        db.retry_dead_review_batch_member(id).unwrap(),
        crate::review_batches::RetryDeadReviewBatchMember::NotRetried
    ));
    assert!(db.list_dead_review_batch_member_candidates().unwrap().is_empty());
    let verdict = serde_json::json!({"batch_id": batch.id,
        "verdict": {"batch_id": batch.id, "pr_url": batch.pr_url, "phase": "pre_merge", "target_sha": batch.target_sha,
        "revision_warranted": false, "summary": "No findings", "findings": [], "contradictions": []}});
    let outcome = db
        .submit_worker_proposal(crate::SubmitWorkerProposalInput {
            execution_id: &retry.id,
            work_item_id: &root,
            kind: boss_protocol::ProposalKind::ReviewVerdict,
            payload_json: &verdict.to_string(),
            idempotency_key: "fallback-verdict",
        })
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Proposed);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
    assert_eq!(db.review_batch_members(&batch.id).unwrap().len(), 2);
}

#[test]
fn fallback_waits_for_pool_reservation_with_its_resolved_driver_visible() {
    let (_dir, db) = open_db();
    let db = db.with_review_pool_size(4);
    db.set_light_review_agy_fallback(false).unwrap();
    exhaust(&db, "claude");
    let (root, batch, member) = solo(&db);
    // Four already-running solo batches occupy every reservation. Their
    // launch identities must not change when fallback is enabled.
    for _ in 0..4 {
        let (_, other, reviewer) = solo(&db);
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status='running', started_at='1' WHERE id=?1",
            [reviewer.execution_id.unwrap()],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET quota_parked_reason=NULL, quota_parked_until=NULL WHERE id=?1",
            [other.id],
        )
        .unwrap();
    }
    db.set_light_review_agy_fallback(true).unwrap();
    assert_agy(&db.review_batch_members(&batch.id).unwrap().remove(0));
    let runtime = db.get_task_runtime(&root).unwrap();
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("review_reservation"));
    assert!(runtime.dispatch_wait_label.unwrap().contains("agy"));
    assert_eq!(
        db.claim_execution_for_dispatch(member.execution_id.as_deref().unwrap())
            .unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert_eq!(db.review_pool_reserved_units().unwrap().0, 4);
}

#[test]
fn credential_recovery_readmits_fallback_while_claude_stays_exhausted() {
    let (_dir, db) = open_db();
    exhaust(&db, "claude");
    db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
        "agy",
        "login expired",
    ))
    .unwrap();
    let (_, batch, original) = solo(&db);
    assert!(batch.quota_parked_reason.is_some());
    let generation = db.driver_credential_failures().unwrap()["agy"].generation.clone();
    assert!(db.clear_driver_credential_failure("agy", &generation).unwrap());
    db.reconcile_review_batches_for_quota().unwrap();
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
    assert_agy(&db.review_batch_members(&batch.id).unwrap().remove(0));
    assert_eq!(
        db.claim_execution_for_dispatch(original.execution_id.as_deref().unwrap())
            .unwrap(),
        DispatchClaimOutcome::Won
    );
}
