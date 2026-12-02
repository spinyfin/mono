use super::driver_exhaustion::*;
use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};

fn quota(reset: Option<i64>) -> ProviderLimitSignal {
    ProviderLimitSignal {
        kind: ProviderLimitKind::QuotaExhausted,
        provider_message: "429: quota exhausted".into(),
        reset_epoch_s: reset,
        retry_after_secs: None,
    }
}
fn now() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

#[test]
fn exhaustion_renormalizes_without_editing_split_and_probes_once() {
    let (_dir, db) = open_db();
    let raw = r#"{"grok":0,"claude":50,"codex":0,"agy":50}"#;
    db.set_metadata("driver_traffic_split", raw).unwrap();
    let product = create_test_product(&db);
    {
        let conn = db.connect().unwrap();
        let observed = now();
        record_exhaustion(&conn, "agy", "first", &quota(None), observed).unwrap();
        assert_eq!(
            load_exhaustion(&conn).unwrap()["agy"].until_epoch_s,
            observed + DRIVER_REPROBE_SECS
        );
        let mut unbounded_hint = quota(None);
        unbounded_hint.retry_after_secs = Some(24 * 60 * 60);
        record_exhaustion(&conn, "agy", "second", &unbounded_hint, observed).unwrap();
        assert_eq!(
            load_exhaustion(&conn).unwrap()["agy"].until_epoch_s,
            observed + DRIVER_REPROBE_SECS,
            "without an absolute reset, even a large retry hint uses the bounded probe interval"
        );
    }
    for index in 0..5 {
        let task = create_test_chore(&db, &product.id, format!("quota rerouting {index}"));
        let exec = create_ready_chore_execution(&db, &task.id);
        assert_eq!(
            db.get_execution_driver_decision(&exec.id)
                .unwrap()
                .unwrap()
                .driver
                .as_deref(),
            Some("claude")
        );
    }
    assert_eq!(db.get_metadata("driver_traffic_split").unwrap().as_deref(), Some(raw));
    // Only agy is funded now; expire the entry to exercise the claim probe.
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let probe_split = db.get_metadata("driver_traffic_split").unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
    }
    let task = create_test_chore(&db, &product.id, "probe one");
    let first = create_ready_chore_execution(&db, &task.id);
    let other = create_test_chore(&db, &product.id, "probe two");
    let second = create_ready_chore_execution(&db, &other.id);
    assert_eq!(
        db.claim_execution_for_dispatch(&first.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert_eq!(db.get_execution(&second.id).unwrap().status, ExecutionStatus::Ready);
    assert!(
        db.refresh_execution_driver_decision(&first.id).is_ok(),
        "the probe owns its launch recheck"
    );
    let entry = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(entry.probe_execution_id.as_deref(), Some(first.id.as_str()));
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET dispatch_not_before=?2 WHERE id=?1",
            params![second.id, now() - 1],
        )
        .unwrap();
    }
    assert_eq!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert!(
        db.list_driver_exhaustion().unwrap().is_empty(),
        "a successful probe restores unrestricted traffic"
    );
    assert_eq!(db.get_metadata("driver_traffic_split").unwrap(), probe_split);
}

#[test]
fn repeated_quota_preserves_counters_latest_reset_and_churn_budget() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "quota retries");
    let mut exec = create_ready_chore_execution(&db, &task.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET transient_failure_count=2, pre_start_failure_count=1 WHERE id=?1",
            [&exec.id],
        )
        .unwrap();
    let observed = now();
    for offset in [3600, 7200, 1800, 5400] {
        let prior = exec.id.clone();
        exec = db
            .requeue_provider_limit(
                &prior,
                "agy",
                &quota(Some(observed + offset)),
                observed,
                "Rerouted after 429 quota exhausted",
            )
            .unwrap()
            .unwrap();
        assert_eq!(exec.status, ExecutionStatus::Ready);
        assert_eq!(exec.transient_failure_count, 2);
        assert_eq!(exec.pre_start_failure_count, 1);
        assert_eq!(db.get_execution(&prior).unwrap().status, ExecutionStatus::Orphaned);
        assert!(db.list_attention_items(&prior).unwrap().is_empty());
    }
    let entries = db.list_driver_exhaustion().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries["agy"].until_epoch_s, observed + 7200);
    assert_eq!(db.count_recent_terminal_executions(&task.id, 0, None).unwrap(), 0);
    assert!(
        db.list_consecutive_unproductive_terminal_execution_ids_since(&task.id, None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn exhausted_pins_models_and_split_wait_until_reset() {
    for mode in ["pin", "model", "split"] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
            .unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, mode);
        let reset = now() + 3600;
        {
            let conn = db.connect().unwrap();
            if mode == "pin" {
                conn.execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&task.id])
                    .unwrap();
            }
            if mode == "model" {
                conn.execute(
                    "UPDATE tasks SET model_override='gemini-3.8-flash-low' WHERE id=?1",
                    [&task.id],
                )
                .unwrap();
            }
            record_exhaustion(&conn, "agy", "failed", &quota(Some(reset)), now()).unwrap();
            record_exhaustion(&conn, "claude", "failed", &quota(Some(reset + 100)), now()).unwrap();
        }
        let exec = create_ready_chore_execution(&db, &task.id);
        assert_eq!(exec.status, ExecutionStatus::Ready);
        assert_eq!(exec.dispatch_not_before.as_deref(), Some(reset.to_string().as_str()));
        assert!(exec.dispatch_wait_reason.as_deref().unwrap().contains("agy"));
        assert_eq!(
            db.claim_execution_for_dispatch(&exec.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
                [now() - 1],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET dispatch_not_before=?2 WHERE id=?1",
                params![exec.id, now() - 1],
            )
            .unwrap();
        }
        assert_eq!(
            db.claim_execution_for_dispatch(&exec.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }
}

#[test]
fn short_rate_limit_delays_without_exhaustion_or_retry_charge() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "short throttle");
    let exec = create_ready_chore_execution(&db, &task.id);
    let driver = db.get_execution_driver_decision(&exec.id).unwrap().unwrap().driver;
    let signal = ProviderLimitSignal {
        kind: ProviderLimitKind::RateLimit,
        provider_message: "429 retry after 8 seconds".into(),
        reset_epoch_s: None,
        retry_after_secs: Some(8),
    };
    let observed = now();
    let resumed = db
        .requeue_provider_limit(
            &exec.id,
            driver.as_deref().unwrap(),
            &signal,
            observed,
            &signal.provider_message,
        )
        .unwrap()
        .unwrap();
    assert_eq!(resumed.transient_failure_count, exec.transient_failure_count);
    assert_eq!(
        resumed.dispatch_not_before.unwrap().parse::<i64>().unwrap(),
        observed + 8
    );
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
    assert_eq!(
        db.refresh_execution_driver_decision(&resumed.id)
            .unwrap()
            .unwrap()
            .driver,
        driver
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&resumed.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
}

#[test]
fn provider_cause_migration_upgrades_existing_database() {
    let (_dir, db) = open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "ALTER TABLE work_executions DROP COLUMN terminal_cause;
            ALTER TABLE work_executions DROP COLUMN provider_resume_id;
            DELETE FROM schema_migrations WHERE id='20261202_0600_execution_provider_limit_cause';",
        )
        .unwrap();
    }
    drop(db);
    let db = WorkDb::open(path).unwrap();
    let conn = db.connect().unwrap();
    assert!(table_has_column(&conn, "work_executions", "terminal_cause").unwrap());
    assert!(table_has_column(&conn, "work_executions", "provider_resume_id").unwrap());
}

#[test]
fn duplicate_provider_reports_adopt_one_successor() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "duplicate reports");
    let exec = create_ready_chore_execution(&db, &task.id);
    let first = db
        .requeue_provider_limit(&exec.id, "agy", &quota(None), now(), "quota")
        .unwrap()
        .unwrap();
    let again = db
        .requeue_provider_limit(&exec.id, "agy", &quota(None), now(), "quota")
        .unwrap()
        .unwrap();
    assert_eq!(first.id, again.id);
}

#[test]
fn board_launch_preserves_a_new_quota_wait() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = crate::test_support::create_test_chore_manual(&db, &product.id, "quota board launch");
    record_exhaustion(
        &db.connect().unwrap(),
        "claude",
        "failed",
        &quota(Some(now() + 3600)),
        now(),
    )
    .unwrap();
    let prepared = db
        .prepare_board_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .build(),
            |_| false,
        )
        .unwrap();
    assert!(!prepared.claimed);
    assert!(prepared.allocation_refusal.is_none());
    assert!(
        prepared.rollback.is_none(),
        "quota wait must survive board-launch cleanup"
    );
    assert_eq!(prepared.execution.status, ExecutionStatus::Ready);
    let conn = db.connect().unwrap();
    let source: String = conn
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [&prepared.execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(source, "driver_quota");
}

#[test]
fn launch_recheck_parks_without_terminal_execution_or_retry_charge() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "launch quota race");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.connect().unwrap().execute("UPDATE work_executions SET status='running', transient_failure_count=2, pre_start_failure_count=1 WHERE id=?1", [&execution.id]).unwrap();
    record_exhaustion(
        &db.connect().unwrap(),
        "claude",
        "other run",
        &quota(Some(now() + 3600)),
        now(),
    )
    .unwrap();
    let err = db.check_provider_before_launch(&execution.id, "claude").unwrap_err();
    let wait = err.downcast_ref::<DriverAllocationWait>().unwrap();
    db.defer_provider_launch(&execution.id, wait).unwrap();
    let execution = db.get_execution(&execution.id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(execution.transient_failure_count, 2);
    assert_eq!(execution.pre_start_failure_count, 1);
    assert!(execution.dispatch_wait_reason.unwrap().contains("claude"));
    assert_eq!(db.count_recent_terminal_executions(&task.id, 0, None).unwrap(), 0);
}

#[test]
fn pool_driver_waits_without_moving_to_another_driver() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "review quota");
    record_exhaustion(
        &db.connect().unwrap(),
        "claude",
        "reviewer",
        &quota(Some(now() + 3600)),
        now(),
    )
    .unwrap();
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(execution.dispatch_wait_reason.unwrap().contains("claude"));
}

#[test]
fn late_quota_report_restores_the_budget_of_an_adopted_resume() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "late quota report");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET transient_failure_count=2, pre_start_failure_count=1 WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
    let generic = db
        .request_resume_execution(&execution.id, 3, now() + 600, "unclassified error")
        .unwrap()
        .unwrap();
    let resumed = db
        .requeue_provider_limit(&execution.id, "agy", &quota(None), now(), "429 quota exhausted")
        .unwrap()
        .unwrap();
    assert_eq!(resumed.id, generic.id);
    assert_eq!(resumed.transient_failure_count, 2);
    assert_eq!(resumed.pre_start_failure_count, 1);
    assert!(resumed.dispatch_not_before.unwrap().parse::<i64>().unwrap() <= now());
    assert_eq!(
        db.get_execution(&execution.id).unwrap().last_error.as_deref(),
        Some("429 quota exhausted")
    );
}
