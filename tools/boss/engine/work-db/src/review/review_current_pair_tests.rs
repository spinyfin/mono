use super::*;

const FLAG: &str = "review_current_pair_fallback";

fn current_pair(db: &WorkDb) {
    db.set_review_drivers(ReviewDrivers {
        drivers: ["claude".into(), "codex".into()],
    })
    .unwrap();
}

fn enable(db: &WorkDb) {
    db.set_metadata(FLAG, "true").unwrap();
}

#[test]
fn parked_solo_moves_to_current_pair_before_stale_deadline() {
    for quota_hold in [false, true] {
        let db = database();
        db.set_review_quota_hold(quota_hold).unwrap();
        hold(&db, "claude", Some(86400));
        hold(&db, "agy", Some(86400));
        let batch = batch_with_single(&db, true);
        let original = db.review_batch_members(&batch.id).unwrap().remove(0);
        assert_eq!(original.requested_driver, "agy");
        assert!(batch.quota_parked_until.unwrap() > boss_engine_utils::epoch_time::now_epoch_secs());
        current_pair(&db);
        // An explicit reviewer pair is eligible even without mainline traffic.
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        enable(&db);
        let outcome = db.reconcile_review_batches_for_quota().unwrap();
        assert_eq!(outcome.readmitted, 1);
        let recovered = db.review_batch(&batch.id).unwrap().unwrap();
        assert_eq!(recovered.quota_parked_until, None);
        assert_eq!(recovered.quota_parked_reason, None);
        let member = db.review_batch_members(&batch.id).unwrap().remove(0);
        assert_eq!(member.requested_driver, "codex");
        assert_eq!(member.id, original.id);
        assert_eq!(member.execution_id, original.execution_id);
        assert_eq!(member.attempt, original.attempt);
        assert_eq!(member.provider_effort, original.provider_effort);
        let registry = boss_engine_driver::DriverRegistry::default();
        let tier = boss_engine_effort::review_role_defaults(boss_engine_effort::ReviewSpawnRole::Solo)
            .model_tier
            .unwrap();
        assert_eq!(
            member.resolved_model,
            (registry
                .get("codex")
                .unwrap()
                .descriptor()
                .model_menu
                .review_model_for_tier)(tier)
        );
        assert_eq!(member.role, original.role);
        assert_eq!(recovered.target_sha, batch.target_sha);
        let id = member.execution_id.as_deref().unwrap();
        assert_eq!(
            db.get_execution_driver_decision(id).unwrap().unwrap().driver.as_deref(),
            Some("codex")
        );
        assert_eq!(
            db.claim_execution_for_dispatch(id).unwrap(),
            crate::DispatchClaimOutcome::Won
        );
    }
}

#[test]
fn initial_dispatch_uses_current_pair_for_short_refusal() {
    for single in [false, true] {
        let db = database();
        current_pair(&db);
        hold(&db, "claude", Some(60));
        hold(&db, "agy", Some(60));
        enable(&db);
        let batch = batch_with_single(&db, single);
        assert!(batch.quota_parked_reason.is_none());
        for member in db.review_batch_members(&batch.id).unwrap() {
            assert_eq!(member.requested_driver, "codex");
            assert_eq!(
                db.claim_execution_for_dispatch(member.execution_id.as_deref().unwrap())
                    .unwrap(),
                crate::DispatchClaimOutcome::Won
            );
        }
    }
}

#[test]
fn all_pair_and_fallback_drivers_exhausted_still_park() {
    let db = database();
    current_pair(&db);
    for driver in crate::review_drivers::eligible_review_drivers() {
        hold(&db, &driver, Some(86400));
    }
    enable(&db);
    let batch = batch_with_single(&db, true);
    assert!(batch.quota_parked_reason.is_some());
    assert_eq!(db.reconcile_review_batches_for_quota().unwrap().readmitted, 0);
    let parked = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(parked.status, ReviewBatchStatus::Collecting);
    assert!(parked.quota_parked_until.unwrap() > boss_engine_utils::epoch_time::now_epoch_secs());
    // The same resolver also admits a healthy funded driver outside the pair.
    // Clearing a refusal itself triggers reconciliation.
    db.clear_driver_refusal("agy").unwrap();
    assert_eq!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_reason, None);
    assert_eq!(db.review_batch_members(&batch.id).unwrap()[0].requested_driver, "agy");
}

#[test]
fn disabled_flag_retains_legacy_solo_park_until_enabled() {
    let db = database();
    hold(&db, "claude", Some(86400));
    hold(&db, "agy", Some(86400));
    let batch = batch_with_single(&db, true);
    current_pair(&db);
    assert_eq!(db.reconcile_review_batches_for_quota().unwrap().readmitted, 0);
    assert_eq!(db.review_batch_members(&batch.id).unwrap()[0].requested_driver, "agy");
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_some()
    );
    enable(&db);
    assert_eq!(db.reconcile_review_batches_for_quota().unwrap().readmitted, 1);
    db.set_metadata(FLAG, "false").unwrap();
    db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(db.review_batch_members(&batch.id).unwrap()[0].requested_driver, "codex");
}

#[test]
fn current_pair_precedes_other_funded_fallbacks() {
    let db = database();
    db.set_review_drivers(ReviewDrivers {
        drivers: ["claude".into(), "agy".into()],
    })
    .unwrap();
    hold(&db, "claude", Some(60));
    enable(&db);
    let batch = batch_with_single(&db, true);
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_eq!(member.requested_driver, "agy");
    assert_eq!(member.role, ReviewBatchMemberRole::ClaudeReviewer);
    assert_eq!(
        db.claim_execution_for_dispatch(member.execution_id.as_deref().unwrap())
            .unwrap(),
        crate::DispatchClaimOutcome::Won
    );
}

#[test]
fn claimed_member_keeps_its_driver() {
    let db = database();
    current_pair(&db);
    enable(&db);
    let batch = batch_with_single(&db, true);
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    let id = member.execution_id.as_deref().unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(id).unwrap(),
        crate::DispatchClaimOutcome::Won
    );
    hold(&db, "claude", Some(86400));
    assert!(
        resolve(&db.connect().unwrap(), &member, id)
            .unwrap_err()
            .is::<crate::DriverAllocationWait>()
    );
    assert_eq!(
        db.review_batch_members(&batch.id).unwrap()[0].requested_driver,
        "claude"
    );
}

#[test]
fn supervisor_uses_the_same_current_pair_resolution() {
    let db = database();
    current_pair(&db);
    enable(&db);
    let batch = batch(&db);
    let conn = db.connect().unwrap();
    conn.execute("UPDATE work_executions SET status='completed' WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id=?1)", [&batch.id]).unwrap();
    conn.execute(
        "UPDATE pr_review_batch_members SET status='reported' WHERE batch_id=?1",
        [&batch.id],
    )
    .unwrap();
    drop(conn);
    hold(&db, "claude", Some(60));
    hold(&db, "agy", Some(60));
    assert_eq!(
        db.try_advance_review_batch_quorum(&batch.id).unwrap(),
        crate::ReviewBatchQuorumOutcome::SupervisorDispatched
    );
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    assert_eq!(supervisor.requested_driver, "codex");
    assert_eq!(
        db.claim_execution_for_dispatch(supervisor.execution_id.as_deref().unwrap())
            .unwrap(),
        crate::DispatchClaimOutcome::Won
    );
}

#[test]
fn two_reviewer_creation_preserves_diversity_with_current_pair_enabled() {
    let db = database();
    current_pair(&db);
    hold(&db, "claude", Some(86400));
    enable(&db);
    let batch = batch(&db);
    let members = db.review_batch_members(&batch.id).unwrap();
    assert_eq!(members.len(), 2);
    let first = members
        .iter()
        .find(|m| m.role == ReviewBatchMemberRole::ClaudeReviewer)
        .unwrap();
    let second = members
        .iter()
        .find(|m| m.role == ReviewBatchMemberRole::CodexReviewer)
        .unwrap();
    assert_eq!(first.requested_driver, "agy");
    assert_eq!(second.requested_driver, "codex");
    assert!(batch.quota_parked_reason.is_none());
}

#[test]
fn exhausted_legacy_solo_reports_all_candidates_and_earliest_reset() {
    let db = database();
    hold(&db, "claude", Some(86400));
    hold(&db, "agy", Some(86400));
    let batch = batch_with_single(&db, true);
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_eq!(member.requested_driver, "agy");
    current_pair(&db);
    hold(&db, "codex", Some(60));
    let reset = effective_exhaustion(&db.connect().unwrap()).unwrap()["codex"]
        .active_refusal_until()
        .unwrap();
    enable(&db);
    let error = resolve(&db.connect().unwrap(), &member, member.execution_id.as_deref().unwrap()).unwrap_err();
    let wait = error.downcast_ref::<crate::DriverAllocationWait>().unwrap();
    for driver in ["agy", "claude", "codex"] {
        assert!(wait.drivers.iter().any(|d| d == driver), "{wait:?}");
    }
    assert_eq!(wait.until_epoch_s, reset);
    db.reconcile_review_batches_for_quota().unwrap();
    let parked = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(parked.quota_parked_until, Some(reset));
    let reason = parked.quota_parked_reason.unwrap();
    for driver in ["agy", "claude", "codex"] {
        assert!(reason.contains(driver), "{reason}");
    }
}
