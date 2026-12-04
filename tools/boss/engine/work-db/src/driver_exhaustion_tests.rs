use super::driver_exhaustion::*;
use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_chore_manual, create_test_product, open_db,
};
use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};

pub(super) fn quota(reset: Option<i64>) -> ProviderLimitSignal {
    ProviderLimitSignal {
        kind: ProviderLimitKind::QuotaExhausted,
        provider_message: "429: quota exhausted".into(),
        reset_epoch_s: reset,
        retry_after_secs: None,
    }
}
fn short_rate_limit() -> ProviderLimitSignal {
    ProviderLimitSignal {
        kind: ProviderLimitKind::RateLimit,
        provider_message: "429 retry after 8 seconds".into(),
        reset_epoch_s: None,
        retry_after_secs: Some(8),
    }
}

pub(super) fn now() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

pub(super) fn quota_snapshot(
    observed: i64,
    windows: &[(f64, Option<i64>, bool)],
) -> boss_protocol::DriverQuotaSnapshot {
    let windows = windows
        .iter()
        .enumerate()
        .map(|(i, (used, reset, applies))| {
            boss_protocol::DriverQuotaLimit::builder()
                .id(i.to_string())
                .label(format!("window {i}"))
                .model_group(if *applies {
                    "Gemini Models"
                } else {
                    "Claude and GPT models"
                })
                .applies_to_dispatch(*applies)
                .used_percent(*used)
                .window(boss_protocol::DriverQuotaWindow::Weekly)
                .maybe_resets_at_epoch_s(*reset)
                .source("fixture")
                .build()
        })
        .collect();
    boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: "agy".into(),
            observed_at_epoch_s: observed,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                windows, 0,
            )),
        }],
        generated_at_epoch_s: Some(observed),
        ..Default::default()
    }
}

#[test]
fn quota_read_uses_last_applicable_reset_and_preserves_configured_shares() {
    let (_dir, db) = open_db();
    let observed = now();
    let split = boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50);
    db.set_driver_traffic_split(split).unwrap();
    let sample = quota_snapshot(
        observed,
        &[
            (100.0, Some(observed + 200), true),
            (100.0, Some(observed + 100), true),
            (100.0, Some(observed + 1000), false),
        ],
    );
    assert!(db.record_quota_snapshot(&sample, observed).unwrap());
    let row = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(row.until_epoch_s, observed + 200);
    assert!(row.provider_message.contains("Gemini Models: window 0"));
    assert_eq!(row.source, DriverExhaustionSource::QuotaRead);
    let availability = db.driver_availability().unwrap();
    assert_eq!(availability.configured, split);
    assert_eq!(availability.effective.unwrap().claude, 100);
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "quota reading allocation");
    let exec = create_ready_chore_execution(&db, &task.id);
    assert_eq!(
        db.get_execution_driver_decision(&exec.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("claude")
    );
    assert_eq!(db.get_driver_traffic_split().unwrap(), split);
    db.record_driver_exhaustion("codex", "failed", &quota(Some(observed + 300)), observed)
        .unwrap();
    let conn = db.connect().unwrap();
    let err = available_drivers(&conn, &["agy", "codex"], None).unwrap_err();
    assert_eq!(
        err.downcast_ref::<DriverAllocationWait>().unwrap().until_epoch_s,
        observed + 200
    );
}

#[test]
fn healthy_week_does_not_mask_exhausted_five_hour_window_or_unrelated_group() {
    let (_dir, db) = open_db();
    let observed = now();
    let sample = quota_snapshot(
        observed,
        &[
            (26.3, Some(observed + 604800), true),
            (100.0, Some(observed + 6662), true),
            (100.0, Some(observed + 700000), false),
        ],
    );
    db.record_quota_snapshot(&sample, observed).unwrap();
    assert_eq!(
        db.list_driver_exhaustion().unwrap()["agy"].until_epoch_s,
        observed + 6662
    );
    let healthy = quota_snapshot(
        observed + 1,
        &[
            (26.3, Some(observed + 604800), true),
            (0.0, Some(observed + 18000), true),
            (100.0, Some(observed + 700000), false),
        ],
    );
    assert!(db.record_quota_snapshot(&healthy, observed + 1).unwrap());
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
}

#[test]
fn cached_stale_pending_and_failed_readings_neither_extend_nor_clear_holds() {
    let (_dir, db) = open_db();
    let observed = now();
    let sample = quota_snapshot(observed, &[(100.0, None, true)]);
    let mut pending = sample.clone();
    pending.pending_drivers.push("agy".into());
    assert!(!db.record_quota_snapshot(&pending, observed).unwrap());
    assert!(db.record_quota_snapshot(&sample, observed).unwrap());
    assert!(!db.record_quota_snapshot(&sample, observed + 100).unwrap());
    assert!(
        !db.record_quota_snapshot(&sample, observed + DRIVER_REPROBE_SECS + 1)
            .unwrap()
    );
    assert_eq!(
        db.list_driver_exhaustion().unwrap()["agy"].until_epoch_s,
        observed + DRIVER_REPROBE_SECS
    );
    let mut failed = sample.clone();
    failed.entries[0].observed_at_epoch_s += 1;
    failed.entries[0].outcome = boss_protocol::DriverQuotaOutcome::Unavailable {
        kind: boss_protocol::DriverQuotaFailureKind::Timeout,
        reason: "timeout".into(),
    };
    assert!(!db.record_quota_snapshot(&failed, observed + 1).unwrap());
    let stale_healthy = quota_snapshot(observed - DRIVER_REPROBE_SECS - 1, &[(0.0, None, true)]);
    assert!(!db.record_quota_snapshot(&stale_healthy, observed).unwrap());
    assert_eq!(
        db.list_driver_exhaustion().unwrap()["agy"].until_epoch_s,
        observed + DRIVER_REPROBE_SECS
    );
}

#[test]
fn past_resets_never_become_new_fifteen_minute_holds() {
    let (_dir, db) = open_db();
    let observed = now();
    for i in 0..3 {
        let sample = quota_snapshot(observed + i, &[(100.0, Some(observed - 1), true)]);
        assert!(!db.record_quota_snapshot(&sample, observed + i).unwrap());
    }
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
}

#[test]
fn a_fresh_exhausted_window_revokes_a_probe_reservation() {
    let (_dir, db) = open_db();
    let observed = now();
    db.record_driver_exhaustion("agy", "failed", &quota(None), observed)
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE metadata SET value=json_set(value, '$.agy.probe_execution_id', 'probe') WHERE key='driver_exhaustion'", []).unwrap();
    }
    let sample = quota_snapshot(observed, &[(100.0, Some(observed + 3600), true)]);
    assert!(db.record_quota_snapshot(&sample, observed).unwrap());
    let row = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(row.probe_execution_id, None);
    let conn = db.connect().unwrap();
    clear_own_probe(&conn, "agy", "probe").unwrap();
    assert_eq!(load_exhaustion(&conn).unwrap()["agy"].until_epoch_s, observed + 3600);
    assert!(
        available_drivers(&conn, &["agy"], Some("probe"))
            .unwrap_err()
            .is::<DriverAllocationWait>()
    );
}

#[test]
fn quota_reads_preserve_failed_request_diagnostics_and_longer_holds() {
    let (_dir, db) = open_db();
    let observed = now();
    db.record_driver_exhaustion("agy", "failed", &quota(Some(observed + 3600)), observed)
        .unwrap();
    let short = quota_snapshot(observed, &[(100.0, Some(observed + 600), true)]);
    assert!(!db.record_quota_snapshot(&short, observed).unwrap());
    let long = quota_snapshot(observed + 1, &[(100.0, Some(observed + 7200), true)]);
    assert!(db.record_quota_snapshot(&long, observed + 1).unwrap());
    let healthy = quota_snapshot(observed + 2, &[(0.0, None, true)]);
    assert!(!db.record_quota_snapshot(&healthy, observed + 2).unwrap());
    let row = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(row.until_epoch_s, observed + 7200);
    assert_eq!(row.window_label.as_deref(), Some("Gemini Models: window 0"));
    assert_eq!(
        row.provider_message,
        "Gemini Models: window 0 quota exhausted (100% used)"
    );
    assert!(matches!(row.source, DriverExhaustionSource::FailedRun { .. }));
}

#[test]
fn a_failed_request_without_reset_keeps_the_longer_reset_known_from_a_quota_read() {
    let (_dir, db) = open_db();
    let observed = now();
    let sample = quota_snapshot(observed, &[(100.0, Some(observed + 7200), true)]);
    db.record_quota_snapshot(&sample, observed).unwrap();
    db.record_driver_exhaustion("agy", "failed", &quota(None), observed)
        .unwrap();
    let row = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(row.until_epoch_s, observed + 7200);
    assert!(row.reset_reported);
    assert_eq!(row.window_label.as_deref(), Some("Gemini Models: window 0"));
    assert_eq!(row.provider_message, "429: quota exhausted");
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
        DispatchClaimOutcome::Rejected,
        "an expired hold still belongs to the claimed probe until it launches or is abandoned"
    );
    assert_eq!(
        db.list_driver_exhaustion().unwrap()["agy"]
            .probe_execution_id
            .as_deref(),
        Some(first.id.as_str())
    );
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='ready' WHERE id=?1", [&first.id])
        .unwrap();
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
        DispatchClaimOutcome::Won,
        "an abandoned reservation transfers to one replacement probe"
    );
    let third_task = create_test_chore(&db, &product.id, "probe three");
    let third = create_ready_chore_execution(&db, &third_task.id);
    assert_eq!(
        db.claim_execution_for_dispatch(&third.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', started_at=?2 WHERE id=?1",
            params![second.id, now_string()],
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET dispatch_not_before=?2 WHERE id=?1",
            params![third.id, now() - 1],
        )
        .unwrap();
    }
    assert_eq!(
        db.claim_execution_for_dispatch(&third.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert!(
        db.list_driver_exhaustion().unwrap().is_empty(),
        "a launched probe restores unrestricted traffic"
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
            .successor()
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
fn record_driver_exhaustion_skips_a_short_rate_limit() {
    let (_dir, db) = open_db();
    db.record_driver_exhaustion("agy", "progression-1", &short_rate_limit(), now())
        .unwrap();
    assert!(
        db.list_driver_exhaustion().unwrap().is_empty(),
        "a short throttle must not mark the driver exhausted"
    );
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
        .successor()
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
        .successor()
        .unwrap();
    let again = db
        .requeue_provider_limit(&exec.id, "agy", &quota(None), now(), "quota")
        .unwrap()
        .successor()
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
    assert_eq!(
        source,
        boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA
    );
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
        .successor()
        .unwrap();
    assert_eq!(resumed.id, generic.id);
    assert_eq!(resumed.transient_failure_count, 2);
    assert_eq!(resumed.pre_start_failure_count, 1);
    match resumed.dispatch_not_before.as_deref() {
        None => {}
        Some(raw) => assert!(
            raw.parse::<i64>().unwrap() <= now(),
            "an adopted quota resume must be claimable immediately when another driver is available"
        ),
    }
    assert_eq!(
        db.get_execution(&execution.id).unwrap().last_error.as_deref(),
        Some("429 quota exhausted")
    );
}

fn review_batch_input(cycle_root_id: &str) -> ReviewBatchCreateInput {
    ReviewBatchCreateInput::builder()
        .cycle_root_id(cycle_root_id)
        .base_sha("base-sha")
        .classification(
            boss_protocol::ReviewClassification::builder()
                .changed_files(vec!["tools/boss/engine/work-db/src/driver_exhaustion.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                .profile(boss_protocol::ReviewProfile::Light)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .additions(8)
                .deletions(1)
                .build(),
        )
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url("https://github.com/example/repo/pull/42")
        .target_sha("head-sha")
        .build()
}

#[test]
fn past_reset_still_holds_the_driver_for_the_minimum_probe_window() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let observed = now();
    record_exhaustion(&conn, "agy", "failed", &quota(Some(observed - 60)), observed).unwrap();
    let until = load_exhaustion(&conn).unwrap()["agy"].until_epoch_s;
    assert!(
        until >= observed + DRIVER_PROBE_HOLD_SECS,
        "a past reset must still exclude the driver for the probe hold; until={until} observed={observed}"
    );
}

#[test]
fn a_codex_batch_member_stays_claimable_when_claude_is_exhausted() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "review quota members");
    record_exhaustion(
        &db.connect().unwrap(),
        "claude",
        "failed",
        &quota(Some(now() + 3600)),
        now(),
    )
    .unwrap();
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(review_batch_input(&root.id), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected a new review batch");
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    let claude = members
        .iter()
        .find(|member| member.requested_driver == "claude")
        .unwrap();
    let codex = members
        .iter()
        .find(|member| member.requested_driver == "codex")
        .unwrap();
    let claude_exec = db.get_execution(claude.execution_id.as_deref().unwrap()).unwrap();
    let codex_exec = db.get_execution(codex.execution_id.as_deref().unwrap()).unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&claude_exec.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(claude_exec.dispatch_wait_reason.unwrap().contains("claude"));
    assert_eq!(
        db.get_execution_driver_decision(&codex_exec.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("codex")
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&codex_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn a_codex_batch_member_waits_on_codex_when_codex_is_exhausted() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "codex reviewer wait");
    let reset = now() + 7200;
    record_exhaustion(&db.connect().unwrap(), "codex", "failed", &quota(Some(reset)), now()).unwrap();
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(review_batch_input(&root.id), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected a new review batch");
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    let claude = members
        .iter()
        .find(|member| member.requested_driver == "claude")
        .unwrap();
    let codex = members
        .iter()
        .find(|member| member.requested_driver == "codex")
        .unwrap();
    let claude_exec = db.get_execution(claude.execution_id.as_deref().unwrap()).unwrap();
    let codex_exec = db.get_execution(codex.execution_id.as_deref().unwrap()).unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&claude_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&codex_exec.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(codex_exec.dispatch_wait_reason.unwrap().contains("codex"));
    assert_eq!(
        codex_exec.dispatch_not_before.as_deref(),
        Some(reset.to_string().as_str())
    );
}

#[test]
fn provider_limit_on_a_batch_member_keeps_role_scoped_recovery() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, &product.id, "batch provider requeue");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(review_batch_input(&root.id), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected a new review batch");
    };
    let member = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.requested_driver == "codex")
        .unwrap();
    let execution_id = member.execution_id.clone().unwrap();
    let ready_before = db
        .list_executions(Some(&root.id))
        .unwrap()
        .into_iter()
        .filter(|execution| execution.kind == ExecutionKind::PrReview && execution.status == ExecutionStatus::Ready)
        .count();
    assert!(matches!(
        db.requeue_provider_limit(&execution_id, "codex", &quota(None), now(), "codex quota")
            .unwrap(),
        ProviderLimitRequeue::OrphanedForRoleRecovery
    ));
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Orphaned
    );
    assert!(matches!(
        db.requeue_provider_limit(&execution_id, "codex", &quota(None), now(), "duplicate quota")
            .unwrap(),
        ProviderLimitRequeue::AlreadySettled
    ));
    let rebound = db.review_batch_member_for_execution(&execution_id).unwrap().unwrap();
    assert_eq!(rebound.id, member.id);
    let ready_after = db
        .list_executions(Some(&root.id))
        .unwrap()
        .into_iter()
        .filter(|execution| execution.kind == ExecutionKind::PrReview && execution.status == ExecutionStatus::Ready)
        .count();
    assert_eq!(ready_after, ready_before - 1);
    assert!(db.list_driver_exhaustion().unwrap().contains_key("codex"));
    let RetryDeadReviewBatchMember::Retried(retry) = db.retry_dead_review_batch_member(&execution_id).unwrap() else {
        panic!("expected a role-scoped retry");
    };
    let retry_member = db.review_batch_member_for_execution(&retry.id).unwrap().unwrap();
    assert_eq!(retry_member.requested_driver, "codex");
    assert_eq!(
        db.get_execution_driver_decision(&retry.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        None
    );
    assert!(
        db.get_execution(&retry.id)
            .unwrap()
            .dispatch_wait_reason
            .unwrap()
            .contains("codex")
    );
}

#[tokio::test]
async fn launch_deferral_clears_workspace_bindings_and_publishes_ready() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "launch quota race bindings");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', cube_lease_id='lease-1',
             cube_workspace_id='ws-1', workspace_path='/tmp/ws-1' WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
    record_exhaustion(
        &db.connect().unwrap(),
        "claude",
        "other run",
        &quota(Some(now() + 3600)),
        now(),
    )
    .unwrap();
    let mut sub = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::ExecutionStatusChanged,
    ));
    let err = db.check_provider_before_launch(&execution.id, "claude").unwrap_err();
    let wait = err.downcast_ref::<DriverAllocationWait>().unwrap();
    db.defer_provider_launch(&execution.id, wait).unwrap();
    let execution = db.get_execution(&execution.id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(execution.cube_lease_id, None);
    assert_eq!(execution.cube_workspace_id, None);
    assert_eq!(execution.workspace_path, None);
    let event = sub.recv().await.expect("running to ready is published");
    match event {
        boss_event_bus::Event::ExecutionStatusChanged {
            execution_id, status, ..
        } => {
            assert_eq!(execution_id, execution.id);
            assert_eq!(status, "ready");
        }
        other => panic!("expected ExecutionStatusChanged, got {other:?}"),
    }
}
#[test]
fn availability_ignores_expired_entries_and_keeps_the_configured_split() {
    let (_dir, db) = open_db();
    let configured = boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50);
    db.set_driver_traffic_split(configured).unwrap();
    let observed = now();
    {
        let conn = db.connect().unwrap();
        record_exhaustion(&conn, "agy", "first", &quota(Some(observed + 3600)), observed).unwrap();
        record_exhaustion(&conn, "agy", "again", &quota(Some(observed + 1800)), observed).unwrap();
        record_exhaustion(&conn, "claude", "expired", &quota(Some(observed + 3600)), observed).unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.claude.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [observed - 10],
        )
        .unwrap();
    }
    let listed = db.list_driver_exhaustion().unwrap();
    assert!(listed.contains_key("agy"));
    assert!(listed.contains_key("claude"), "diagnostics still list expired rows");
    let availability = db.driver_availability().unwrap();
    assert_eq!(availability.configured, configured);
    assert_eq!(availability.configured, db.get_driver_traffic_split().unwrap());
    assert_eq!(availability.blocked.len(), 1);
    assert_eq!(availability.blocked[0].driver, "agy");
    assert!(!availability.blocked[0].probing);
    assert_eq!(
        availability.effective,
        Some(boss_protocol::DriverTrafficSplit::new(0, 100, 0, 0))
    );
    assert!(!availability.all_unavailable);
    assert!(
        availability
            .exclusions
            .iter()
            .any(|line| line.starts_with("agy excluded: quota exhausted until ")),
        "{:?}",
        availability.exclusions
    );
}

#[test]
fn availability_treats_a_live_probe_hold_as_blocked() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let product = create_test_product(&db);
    {
        let conn = db.connect().unwrap();
        record_exhaustion(&conn, "agy", "failed", &quota(None), now()).unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
    }
    let task = create_test_chore(&db, &product.id, "probe hold");
    let probe = create_ready_chore_execution(&db, &task.id);
    assert_eq!(
        db.claim_execution_for_dispatch(&probe.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    let availability = db.driver_availability().unwrap();
    assert_eq!(availability.blocked.len(), 1);
    assert_eq!(availability.blocked[0].driver, "agy");
    assert!(availability.blocked[0].probing);
    assert!(availability.all_unavailable);
    assert_eq!(availability.effective, None);
    assert_eq!(
        availability.configured,
        boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100)
    );
}

#[test]
fn availability_names_the_all_drivers_unavailable_case() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25))
        .unwrap();
    let reset = now() + 3600;
    {
        let conn = db.connect().unwrap();
        for driver in boss_protocol::DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            record_exhaustion(&conn, driver, "failed", &quota(Some(reset)), now()).unwrap();
        }
    }
    let availability = db.driver_availability().unwrap();
    assert!(availability.all_unavailable);
    assert_eq!(availability.effective, None);
    assert_eq!(availability.blocked.len(), 4);
    assert_eq!(
        availability.configured,
        boss_protocol::DriverTrafficSplit::new(25, 25, 25, 25)
    );
}

fn stored_exhaustion(db: &WorkDb) -> String {
    db.connect()
        .unwrap()
        .query_row("SELECT value FROM metadata WHERE key='driver_exhaustion'", [], |r| {
            r.get(0)
        })
        .unwrap()
}

#[test]
fn availability_read_never_rewrites_the_stored_exhaustion_row() {
    let (_dir, db) = open_db();
    {
        let conn = db.connect().unwrap();
        record_exhaustion(&conn, "agy", "failed", &quota(None), now()).unwrap();
        // An expired row whose probe owner no longer exists: dispatch would
        // clear the owner and persist; a display read must only project it.
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1, '$.agy.probe_execution_id', 'gone') \
             WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
    }
    let before = stored_exhaustion(&db);
    let availability = db.driver_availability().unwrap();
    assert!(availability.blocked.is_empty());
    assert_eq!(stored_exhaustion(&db), before);
}

#[test]
fn availability_records_whether_the_provider_reported_a_reset() {
    let (_dir, db) = open_db();
    {
        let conn = db.connect().unwrap();
        record_exhaustion(&conn, "agy", "failed", &quota(None), now()).unwrap();
        record_exhaustion(&conn, "codex", "failed", &quota(Some(now() + 3600)), now()).unwrap();
    }
    let availability = db.driver_availability().unwrap();
    let flag = |driver: &str| {
        availability
            .blocked
            .iter()
            .find(|b| b.driver == driver)
            .unwrap()
            .reset_reported
    };
    assert!(!flag("agy"));
    assert!(flag("codex"));
}

#[test]
fn allocation_audit_records_the_exhausted_drivers_the_decision_skipped() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
        .unwrap();
    let product = create_test_product(&db);
    let reset = now() + 3600;
    record_exhaustion(&db.connect().unwrap(), "agy", "failed", &quota(Some(reset)), now()).unwrap();
    let task = create_test_chore(&db, &product.id, "audit skipped driver");
    let exec = create_ready_chore_execution(&db, &task.id);
    let decision = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_eq!(decision.driver.as_deref(), Some("claude"));
    let raw: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
            [&exec.id],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let exclusions = snapshot["exclusions"].as_array().unwrap();
    assert!(
        exclusions.iter().any(|value| {
            value.as_str().is_some_and(|text| {
                text.starts_with("agy: quota exhausted until ")
                    && text.contains(&boss_engine_utils::iso8601::format_epoch_iso8601(reset))
            })
        }),
        "audit must list the driver this allocation skipped; got {snapshot}"
    );
    assert!(
        exclusions.iter().all(|value| {
            value
                .as_str()
                .is_none_or(|text| !text.starts_with("claude: quota exhausted"))
        }),
        "the chosen driver was not exhausted; got {snapshot}"
    );
}

#[test]
fn allocation_audit_does_not_exclude_its_reserved_probe_after_split_change() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let product = create_test_product(&db);
    record_exhaustion(&db.connect().unwrap(), "agy", "failed", &quota(None), now() - 3600).unwrap();
    let task = create_test_chore(&db, &product.id, "audit reserved probe");
    let exec = create_ready_chore_execution(&db, &task.id);
    assert_eq!(
        db.claim_execution_for_dispatch(&exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_eq!(
        db.list_driver_exhaustion().unwrap()["agy"]
            .probe_execution_id
            .as_deref(),
        Some(exec.id.as_str())
    );
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
        .unwrap();
    db.refresh_execution_driver_decision(&exec.id).unwrap();
    let raw: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
            [&exec.id],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(
        snapshot["exclusions"].as_array().unwrap().iter().all(|value| {
            value
                .as_str()
                .is_none_or(|text| !text.starts_with("agy: quota exhausted"))
        }),
        "the reserved probe stays eligible; got {snapshot}"
    );
}

#[test]
fn launch_deferral_clears_quota_wait_when_the_driver_returns() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "stale quota label");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running' WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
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
    let parked = db.get_execution(&execution.id).unwrap();
    assert!(parked.dispatch_wait_reason.unwrap().contains("claude"));
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.claude.until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [now() - 1],
        )
        .unwrap();
    }
    db.refresh_execution_driver_decision(&execution.id).unwrap();
    let refreshed = db.get_execution(&execution.id).unwrap();
    assert_eq!(refreshed.dispatch_wait_reason, None);
    assert_eq!(refreshed.dispatch_not_before, None);
    let source: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [&execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(source, None);
}
