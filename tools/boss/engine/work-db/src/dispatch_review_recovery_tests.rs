use super::*;
use crate::test_support::{create_active_chore, create_product, open_db};

fn bounced(db: &WorkDb, status: &str) -> String {
    let id = create_active_chore(db, &create_product(db), "interrupted review");
    db.update_work_item(
        &id,
        WorkItemPatch::builder()
            .status(status)
            .pr_url("https://github.com/acme/widget/pull/9")
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET autostart = 0, dispatch_failed_reason = 'no_eligible_host',
         dispatch_failed_error = 'unavailable', dispatch_failed_at = '1' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    id
}

fn task(db: &WorkDb, id: &str) -> Task {
    query_task(&db.connect().unwrap(), id).unwrap().unwrap()
}

#[test]
fn legacy_restore_refuses_closed_pr_without_task_or_execution_effects() {
    for state in [PrOpenState::Merged, PrOpenState::ClosedUnmerged] {
        let (_dir, db) = open_db();
        let db = db.with_pr_state_checker(Arc::new(FakePrStateChecker::always(state)));
        let id = bounced(&db, "todo");
        let before = task(&db, &id);
        let err = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(&id)
                    .explicit_start(true)
                    .build(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("no longer open"), "{err:#}");
        assert_eq!(
            serde_json::to_value(task(&db, &id)).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        assert!(db.list_executions(Some(&id)).unwrap().is_empty());
    }
}

#[test]
fn legacy_recovery_restores_review_and_clears_stamp_atomically() {
    let (_dir, db) = open_db();
    let id = bounced(&db, "todo");
    let execution = db
        .retry_pr_review_after_dispatch_failure(&id, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap()
        .unwrap();
    assert_eq!(execution.kind, ExecutionKind::PrReview);
    assert_eq!(task(&db, &id).status, TaskStatus::InReview);
    assert!(task(&db, &id).dispatch_failed_reason.is_none());
}

#[test]
fn parks_do_not_enter_review_or_reenable_autostart() {
    for reason in [
        CHURN_GUARD_DISPATCH_FAILED_REASON,
        DELIBERATE_PARK_DISPATCH_FAILED_REASON,
    ] {
        for status in ["todo", "active", "in_review"] {
            let (_dir, db) = open_db();
            let id = bounced(&db, status);
            assert_eq!(
                db.bounce_dispatch_failed_to_backlog(&id, reason, "park").unwrap(),
                status != "in_review"
            );
            let after = task(&db, &id);
            if status == "in_review" {
                assert_eq!(after.status, TaskStatus::InReview);
                assert_eq!(after.dispatch_failed_reason.as_deref(), Some("no_eligible_host"));
            } else {
                assert_eq!(after.status, TaskStatus::Todo);
                assert!(!after.autostart);
                assert_eq!(after.dispatch_failed_reason.as_deref(), Some(reason));
            }
        }
    }
}

#[test]
fn reconcile_preserves_recovery_stamp_for_bare_failed_review_and_ineligible_host() {
    for quarantine in [false, true] {
        let (_dir, db) = open_db();
        let id = bounced(&db, "in_review");
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
        // No capabilities: enabled alone cannot establish reviewer eligibility.
        db.connect()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO hosts (id, pool_size, enabled, created_at) VALUES ('local', 1, 1, '1')",
                [],
            )
            .unwrap();
        if quarantine {
            db.write_local_worker_quarantine(&LocalWorkerQuarantine {
                executions: [("historical-exec".to_owned(), "another-item".to_owned())].into(),
                scan_error: None,
            })
            .unwrap();
            assert!(db.local_dispatch_quarantine_reason().unwrap().is_some());
        }
        assert_eq!(
            db.reconcile_stale_attention_signals().unwrap().dispatch_banners_cleared,
            0
        );
        assert_eq!(
            task(&db, &id).dispatch_failed_reason.as_deref(),
            Some("no_eligible_host")
        );
        assert!(db.list_dispatch_failed_recovery_candidates(1).unwrap().contains(&id));
    }
}

#[test]
fn legacy_start_reuses_queued_ci_remediation_without_minting_a_reviewer() {
    let (_dir, db) = open_db();
    let db = db.with_pr_state_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
    let id = bounced(&db, "todo");
    let existing = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&id)
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let resumed = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&id)
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    assert_eq!(resumed.id, existing.id);
    assert_eq!(resumed.kind, ExecutionKind::CiRemediation);
    assert_eq!(db.list_executions(Some(&id)).unwrap().len(), 1);
    assert_eq!(task(&db, &id).status, TaskStatus::Todo);
}

#[test]
fn legacy_start_reuses_queued_review_and_replaces_a_stale_running_review() {
    for stale in [false, true] {
        let (_dir, db) = open_db();
        let db = db.with_pr_state_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
        let id = bounced(&db, "todo");
        let existing = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&id)
                    .kind(ExecutionKind::PrReview)
                    .status(if stale {
                        ExecutionStatus::Running
                    } else {
                        ExecutionStatus::Ready
                    })
                    .build(),
            )
            .unwrap();
        let resumed = db
            .request_execution_with_live_check(
                RequestExecutionInput::builder()
                    .work_item_id(&id)
                    .explicit_start(true)
                    .build(),
                |_| false,
            )
            .unwrap();
        if stale {
            assert_ne!(resumed.id, existing.id);
            assert_eq!(
                db.get_execution(&existing.id).unwrap().status,
                ExecutionStatus::Abandoned
            );
        } else {
            assert_eq!(resumed.id, existing.id);
        }
        assert_eq!(resumed.kind, ExecutionKind::PrReview);
        assert_eq!(task(&db, &id).status, TaskStatus::InReview);
        assert!(task(&db, &id).dispatch_failed_reason.is_none());
    }
}
