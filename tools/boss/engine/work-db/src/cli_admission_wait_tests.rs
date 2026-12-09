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
fn admission_repark_shortens_long_mixed_and_quota_deadlines() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "admission shortens long deadline");
    let exec = create_ready_chore_execution(&db, &task.id);
    let t = now();

    // Mixed wait carries source `driver_cli_admission` and a long quota deadline.
    let mut mixed = admission(t);
    mixed.drivers.push("codex".to_owned());
    mixed.until_epoch_s = t + 3600;
    db.park_driver_allocation(&exec.id, &mixed).unwrap();
    assert_eq!(
        db.get_execution(&exec.id).unwrap().dispatch_not_before.as_deref(),
        Some((t + 3600).to_string().as_str())
    );

    // Re-parking as admission-only must replace the long quota deadline with the
    // short admission retry window, not retain the old 1-hour deadline.
    let short_wait = admission(t + 5);
    let expected_short = short_wait.until_epoch_s.to_string();
    db.park_driver_allocation(&exec.id, &short_wait).unwrap();
    let shortened = db.get_execution(&exec.id).unwrap();
    assert_eq!(shortened.dispatch_not_before.as_deref(), Some(expected_short.as_str()));
    assert_eq!(
        source_of(&db, &exec.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
    );

    // A subsequent admission-only heartbeat does not churn the shortened deadline.
    db.park_driver_allocation(&exec.id, &admission(t + 10)).unwrap();
    let stable = db.get_execution(&exec.id).unwrap();
    assert_eq!(stable.dispatch_not_before, shortened.dispatch_not_before);
    assert_eq!(stable.dispatch_wait_reason, shortened.dispatch_wait_reason);

    // Quota-only to admission-only also shortens a long quota deadline.
    let quota_wait = DriverAllocationWait {
        drivers: vec!["claude".to_owned()],
        until_epoch_s: t + 7200,
        split: None,
        credentials: false,
        admission: None,
    };
    db.park_driver_allocation(&exec.id, &quota_wait).unwrap();
    assert_eq!(
        source_of(&db, &exec.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA)
    );
    let after_quota_wait = admission(t + 15);
    db.park_driver_allocation(&exec.id, &after_quota_wait).unwrap();
    let after_quota = db.get_execution(&exec.id).unwrap();
    assert_eq!(
        after_quota.dispatch_not_before.as_deref(),
        Some(after_quota_wait.until_epoch_s.to_string().as_str())
    );
    assert_eq!(
        source_of(&db, &exec.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
    );
}

#[test]
fn unscheduled_wait_code_follows_the_parked_reason() {
    let reasons_at = |cause, label: &str, until: i64| {
        let map = std::collections::BTreeMap::from([("claude".to_owned(), label.to_owned())]);
        crate::review_batch_quota::format_reviewer_driver_park_reason(&map, until, cause)
    };
    assert_eq!(
        parked_wait_code(&reasons_at(ParkCause::Quota, "limit", 100)),
        DISPATCH_WAIT_REASON_DRIVER_QUOTA
    );
    // Provider-supplied quota refusal text mentioning CLI admission must not
    // misclassify a quota park as an admission wait.
    assert_eq!(
        parked_wait_code(&reasons_at(ParkCause::Quota, "CLI admission pending", 100)),
        DISPATCH_WAIT_REASON_DRIVER_QUOTA
    );
    assert_eq!(
        parked_wait_code(&reasons_at(
            ParkCause::Quota,
            "provider error; CLI admission pending",
            100
        )),
        DISPATCH_WAIT_REASON_DRIVER_QUOTA
    );
    assert_eq!(
        parked_wait_code(&reasons_at(ParkCause::Admission, "CLI admission refused: x", 100)),
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    );
    assert_eq!(
        parked_wait_code(&reasons_at(ParkCause::Mixed, "CLI admission refused: x", 100)),
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    );
    // The admission-only reason carries no rolling timestamp.
    assert_eq!(
        reasons_at(ParkCause::Admission, "CLI admission refused: x", 100),
        reasons_at(ParkCause::Admission, "CLI admission refused: x", 1_800_000_000)
    );
}

#[test]
fn review_batch_admission_park_does_not_churn_and_recovers() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "batch admission");
    let root2 = create_test_chore_manual(&db, &product.id, "batch admission capacity blocker");
    let crate::review_batches::ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch_for_pool(super::review_batch_input(&root.id), "example/repo", 8)
        .unwrap()
    else {
        panic!("expected batch");
    };
    let mut input2 = super::review_batch_input(&root2.id);
    input2.pr_number = 43;
    input2.pr_url = "https://github.com/example/repo/pull/43".to_owned();
    let crate::review_batches::ReviewBatchDispatch::Created { batch: batch2, .. } = db
        .create_pre_merge_review_batch_for_pool(input2, "example/repo", 8)
        .unwrap()
    else {
        panic!("expected second batch");
    };
    let members: Vec<String> = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .filter_map(|m| m.execution_id)
        .collect();
    assert!(!members.is_empty());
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
    let first_reason = first.quota_parked_reason.as_deref().unwrap();
    assert_eq!(
        parked_wait_code(first_reason),
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    );
    for id in &members {
        assert_eq!(
            source_of(&db, id).as_deref(),
            Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
        );
        assert_eq!(
            db.claim_execution_for_dispatch(id).unwrap(),
            DispatchClaimOutcome::Rejected,
            "parked batch member must not be claimable"
        );
    }
    assert!(!park(t + 7), "a later heartbeat with a rolled deadline is a no-op");
    let again = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(first.quota_parked_until, again.quota_parked_until);
    assert_eq!(first.quota_parked_reason, again.quota_parked_reason);
    assert_eq!(first.updated_at, again.updated_at);

    // While `batch2` occupies all 4 reservation units, readmission waits and
    // leaves the admission-parked batch parked.
    let no_cap = db.reconcile_review_batches_for_quota_for_pool(4).unwrap();
    assert_eq!(no_cap.readmitted, 0);
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_some()
    );

    // Free pool capacity; reconcile readmits the batch, clears park fields and
    // member stamps, and members become claimable.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            [&batch2.id],
        )
        .unwrap();
    }
    let outcome = db.reconcile_review_batches_for_quota_for_pool(4).unwrap();
    assert_eq!(outcome.readmitted, 1);
    assert!(outcome.should_kick_scheduler());
    let recovered = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(recovered.quota_parked_reason, None);
    assert_eq!(recovered.quota_parked_until, None);
    for id in &members {
        let exec = db.get_execution(id).unwrap();
        assert_eq!(exec.dispatch_not_before, None);
        assert_eq!(exec.dispatch_wait_reason, None);
        assert_eq!(source_of(&db, id), None);
        assert_eq!(
            db.claim_execution_for_dispatch(id).unwrap(),
            DispatchClaimOutcome::Won,
            "recovered batch member must be claimable"
        );
    }
}

#[test]
fn review_batch_admission_repark_shortens_long_quota_and_mixed_deadlines() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "batch transition");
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
    let park_with = |waits: &[DriverAllocationWait]| {
        let live = db.review_batch(&batch.id).unwrap().unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        let plan = park_batch_for_waits_in_tx(&tx, &live, &members, waits, &mut pending).unwrap();
        tx.commit().unwrap();
        plan
    };

    // Quota-only park with a long deadline, then transition to admission-only.
    let quota_wait = DriverAllocationWait {
        drivers: vec!["claude".to_owned()],
        until_epoch_s: t + 3600,
        split: None,
        credentials: false,
        admission: None,
    };
    let quota_plan = park_with(&[quota_wait]).expect("quota park writes");
    assert_eq!(quota_plan.cause, ParkCause::Quota);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until,
        Some(t + 3600)
    );

    let adm_wait = admission(t + 5);
    let adm_plan = park_with(std::slice::from_ref(&adm_wait)).expect("admission repark writes");
    assert_eq!(adm_plan.cause, ParkCause::Admission);
    assert_eq!(adm_plan.until, adm_wait.until_epoch_s);
    let after_quota = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(after_quota.quota_parked_until, Some(adm_wait.until_epoch_s));
    for id in &members {
        assert_eq!(
            db.get_execution(id).unwrap().dispatch_not_before.as_deref(),
            Some(adm_wait.until_epoch_s.to_string().as_str())
        );
    }
    assert!(
        park_with(&[admission(t + 10)]).is_none(),
        "subsequent admission heartbeat does not churn"
    );

    // Mixed park with a long quota deadline, then transition to admission-only.
    let mut mixed_wait = admission(t + 12);
    mixed_wait.drivers.push("codex".to_owned());
    mixed_wait.until_epoch_s = t + 7200;
    let mixed_plan = park_with(&[mixed_wait]).expect("mixed park writes");
    assert_eq!(mixed_plan.cause, ParkCause::Mixed);
    assert_eq!(mixed_plan.until, t + 7200);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until,
        Some(t + 7200)
    );

    let adm_after_mixed = admission(t + 15);
    let repark_plan = park_with(std::slice::from_ref(&adm_after_mixed)).expect("admission repark after mixed writes");
    assert_eq!(repark_plan.cause, ParkCause::Admission);
    assert_eq!(repark_plan.until, adm_after_mixed.until_epoch_s);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until,
        Some(adm_after_mixed.until_epoch_s)
    );
    assert!(
        park_with(&[admission(t + 20)]).is_none(),
        "subsequent admission heartbeat after mixed transition does not churn"
    );
}

#[test]
fn review_batch_mixed_park_recovers_on_early_quota_recovery() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "batch mixed recovery");
    let crate::review_batches::ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(super::review_batch_input(&root.id), "example/repo")
        .unwrap()
    else {
        panic!("expected batch");
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    let member_exec_ids: Vec<String> = members.iter().filter_map(|m| m.execution_id.clone()).collect();
    let quota_driver = members
        .iter()
        .map(|m| m.requested_driver.as_str())
        .find(|d| *d != "claude")
        .unwrap_or("codex")
        .to_owned();
    let t = now();

    // Park the batch on a mixed wait (claude CLI admission + quota on the other driver).
    {
        let conn = db.connect().unwrap();
        record_exhaustion(&conn, &quota_driver, "rate limited", &quota(Some(t + 3600)), t).unwrap();
    }
    let quota_wait = DriverAllocationWait {
        drivers: vec![quota_driver.clone()],
        until_epoch_s: t + 3600,
        split: None,
        credentials: false,
        admission: None,
    };
    let plan = {
        let live = db.review_batch(&batch.id).unwrap().unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        let plan = park_batch_for_waits_in_tx(&tx, &live, &member_exec_ids, &[admission(t), quota_wait], &mut pending)
            .unwrap()
            .expect("mixed batch park writes");
        tx.commit().unwrap();
        plan
    };
    assert_eq!(plan.cause, ParkCause::Mixed);
    assert_eq!(plan.until, t + 3600);
    assert_eq!(
        parked_wait_code(&plan.reason),
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    );
    assert!(plan.reason.contains("quota reset or retry at"), "{}", plan.reason);
    assert!(plan.reason.contains("CLI admission pending"), "{}", plan.reason);
    for id in &member_exec_ids {
        assert_eq!(
            source_of(&db, id).as_deref(),
            Some(DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
        );
        assert_eq!(
            db.claim_execution_for_dispatch(id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
    }

    // Early quota recovery clears the quota hold and immediately reconciles and
    // readmits the mixed-parked batch, clearing park fields and member stamps.
    assert!(db.clear_driver_refusal(&quota_driver).unwrap());
    let recovered = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(recovered.quota_parked_reason, None);
    assert_eq!(recovered.quota_parked_until, None);
    for id in &member_exec_ids {
        let exec = db.get_execution(id).unwrap();
        assert_eq!(exec.dispatch_not_before, None);
        assert_eq!(exec.dispatch_wait_reason, None);
        assert_eq!(source_of(&db, id), None);
        assert_eq!(db.claim_execution_for_dispatch(id).unwrap(), DispatchClaimOutcome::Won);
    }
}

#[test]
fn open_revision_admission_hold_uses_pending_tone() {
    struct OpenPr;
    impl crate::PrStateChecker for OpenPr {
        fn check(&self, _pr_url: &str) -> anyhow::Result<crate::PrOpenState> {
            Ok(crate::PrOpenState::Open)
        }
    }

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let parent = create_test_chore_manual(&db, &product.id, "Parent PR");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/99' WHERE id = ?1",
            [&parent.id],
        )
        .unwrap();
    }
    let rev = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .name("Fix findings")
                .description("Fix findings")
                .autostart(true)
                .build(),
            &OpenPr,
        )
        .unwrap();
    let exec = create_ready_chore_execution(&db, &rev.id);
    let wait = admission(now());
    db.park_driver_allocation(&exec.id, &wait).unwrap();

    let tree = db.get_work_tree(&product.id).unwrap();
    let parent_card = tree.chores.iter().find(|c| c.id == parent.id).unwrap();
    let rev_status = parent_card
        .in_progress_revision_status
        .as_ref()
        .expect("parent must report open revision status");
    assert_eq!(rev_status.tone, "pending");
    assert_eq!(rev_status.summary, wait.to_string());
}
