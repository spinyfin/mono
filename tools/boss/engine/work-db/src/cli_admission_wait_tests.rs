//! CLI admission holds across the dispatch wait lifecycle. The producer that
//! detects a refusal lives elsewhere, so these tests build the wait directly.

use super::*;
use crate::review_batch_quota::{ParkCause, park_batch_for_waits_in_tx, parked_wait_code};
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
};

fn admission(now: i64) -> DriverAllocationWait {
    DriverAllocationWait::cli_admission(vec!["claude".to_owned()], "sign-in required", now)
}

fn source_of(db: &WorkDb, id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn displayed_labels_name_the_cause() {
    let t = now();
    let only = admission(t).to_string();
    assert_eq!(only, "Waiting for claude CLI admission: sign-in required");
    let mut mixed = admission(t);
    mixed.drivers.push("codex".to_owned());
    let mixed = mixed.to_string();
    assert!(mixed.contains("codex quota reset at"), "{mixed}");
    assert!(mixed.contains("claude CLI admission: sign-in required"), "{mixed}");
    let quota = DriverAllocationWait {
        drivers: vec!["claude".to_owned()],
        until_epoch_s: t + 60,
        split: None,
        credentials: false,
        admission: None,
    }
    .to_string();
    assert!(quota.starts_with("Waiting for claude quota reset at"), "{quota}");
}

#[test]
fn board_launch_is_held_then_recovers() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, &product.id, "admission board launch");
    let prepared = db
        .prepare_board_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .build(),
            |_| false,
        )
        .unwrap();
    let id = prepared.execution.id.clone();
    // A fixture hold on the freshly created pinned board execution.
    let wait = admission(now());
    db.park_driver_allocation(&id, &wait).unwrap();
    let held = db.get_execution(&id).unwrap();
    assert_eq!(held.status, ExecutionStatus::Ready);
    assert_eq!(
        source_of(&db, &id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
    );
    assert_eq!(held.dispatch_wait_reason.as_deref(), Some(wait.to_string().as_str()));
    assert_eq!(
        db.claim_execution_for_dispatch(&id).unwrap(),
        DispatchClaimOutcome::Rejected
    );

    // Allocation succeeds again: the stale hold is cleared and it can launch.
    db.refresh_execution_driver_decision(&id).unwrap();
    let recovered = db.get_execution(&id).unwrap();
    assert!(recovered.dispatch_not_before.is_none());
    assert!(source_of(&db, &id).is_none());
    assert_eq!(db.claim_execution_for_dispatch(&id).unwrap(), DispatchClaimOutcome::Won);
}

#[test]
fn new_board_launch_stays_ready_under_an_admission_hold() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, &product.id, "admission stays ready");
    let exec = create_ready_chore_execution(&db, &task.id);
    db.park_driver_allocation(&exec.id, &admission(now())).unwrap();
    let prepared = db
        .prepare_board_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .build(),
            |_| false,
        )
        .unwrap();
    assert!(!prepared.claimed);
    assert!(prepared.rollback.is_none(), "an admission wait survives board cleanup");
    assert_eq!(prepared.execution.status, ExecutionStatus::Ready);
    assert_eq!(
        source_of(&db, &prepared.execution.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
    );
}

#[test]
fn repeated_admission_park_is_idempotent_while_deadline_is_future() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "admission no churn");
    let exec = create_ready_chore_execution(&db, &task.id);
    let t = now();
    db.park_driver_allocation(&exec.id, &admission(t)).unwrap();
    let first = db.get_execution(&exec.id).unwrap();
    db.park_driver_allocation(&exec.id, &admission(t + 5)).unwrap();
    let second = db.get_execution(&exec.id).unwrap();
    assert_eq!(first.dispatch_not_before, second.dispatch_not_before);
    assert_eq!(first.dispatch_wait_reason, second.dispatch_wait_reason);
}

#[test]
fn mixed_wait_is_released_by_early_quota_recovery() {
    let (_dir, db) = open_db();
    let observed = now();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "mixed wait");
    let exec = create_ready_chore_execution(&db, &task.id);
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    db.record_quota_snapshot(
        &quota_snapshot(observed, &[(100.0, Some(observed + 7200), true)]),
        observed,
    )
    .unwrap();
    let mut wait = admission(observed);
    wait.drivers.push("agy".to_owned());
    wait.until_epoch_s = observed + 600;
    db.park_driver_allocation(&exec.id, &wait).unwrap();
    assert_eq!(
        source_of(&db, &exec.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
    );
    db.record_quota_snapshot(&quota_snapshot(observed + 2, &[(0.0, None, true)]), observed + 2)
        .unwrap();
    let recovered = db.get_execution(&exec.id).unwrap();
    assert!(recovered.dispatch_not_before.is_none(), "{recovered:?}");
}

#[test]
fn unscheduled_wait_code_follows_the_parked_reason() {
    let quota = DriverAllocationWait {
        drivers: vec!["claude".into()],
        until_epoch_s: 100,
        split: None,
        credentials: false,
        admission: None,
    };
    let reasons = |cause, label: &str| {
        let map = std::collections::BTreeMap::from([("claude".to_owned(), label.to_owned())]);
        crate::review_batch_quota::format_reviewer_driver_park_reason(&map, quota.until_epoch_s, cause)
    };
    assert_eq!(
        parked_wait_code(&reasons(ParkCause::Quota, "limit")),
        DISPATCH_WAIT_REASON_DRIVER_QUOTA
    );
    assert_eq!(
        parked_wait_code(&reasons(ParkCause::Admission, "CLI admission refused: x")),
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    );
    assert_eq!(
        parked_wait_code(&reasons(ParkCause::Mixed, "CLI admission refused: x")),
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    );
    // The admission-only reason carries no rolling time.
    assert!(!reasons(ParkCause::Admission, "x").contains("20"));
}

#[test]
fn review_batch_admission_park_does_not_churn_across_heartbeats() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "batch admission");
    let crate::review_batches::ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(super::review_batch_input(&root.id), "example/repo")
        .unwrap()
    else {
        panic!("expected batch");
    };
    let members: Vec<String> = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .filter_map(|m| m.execution_id)
        .collect();
    let t = now();
    let park = |at: i64| {
        let live = db.review_batch(&batch.id).unwrap().unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        let plan = park_batch_for_waits_in_tx(&tx, &live, &members, &[admission(at)], &mut pending).unwrap();
        tx.commit().unwrap();
        plan.is_some()
    };
    assert!(park(t), "first park writes");
    let first = db.review_batch(&batch.id).unwrap().unwrap();
    assert!(first.quota_parked_reason.as_deref().unwrap().contains("CLI admission"));
    for id in &members {
        assert_eq!(
            source_of(&db, id).as_deref(),
            Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
        );
    }
    assert!(!park(t + 7), "a later heartbeat with a rolled deadline is a no-op");
    let again = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(first.quota_parked_until, again.quota_parked_until);
    assert_eq!(first.quota_parked_reason, again.quota_parked_reason);
    assert_eq!(first.updated_at, again.updated_at);
}
