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

fn agy_limit(id: &str, group: &str, used: f64, reset: i64, applies: bool) -> boss_protocol::DriverQuotaLimit {
    let five_hour = id.ends_with("-5h");
    boss_protocol::DriverQuotaLimit::builder()
        .id(id)
        .label(if five_hour { "5h" } else { "weekly" })
        .model_group(group)
        .applies_to_dispatch(applies)
        .used_percent(used)
        .window(if five_hour {
            boss_protocol::DriverQuotaWindow::from_minutes(300)
        } else {
            boss_protocol::DriverQuotaWindow::Weekly
        })
        .resets_at_epoch_s(reset)
        .source("agy --print /usage")
        .build()
}

fn agy_fanout_snapshot(
    observed: i64,
    gemini: Vec<boss_protocol::DriverQuotaLimit>,
    third_party: Vec<boss_protocol::DriverQuotaLimit>,
) -> boss_protocol::DriverQuotaSnapshot {
    boss_protocol::DriverQuotaSnapshot {
        entries: vec![
            boss_protocol::DriverQuotaEntry {
                driver: boss_protocol::DRIVER_SLUG_AGY.into(),
                observed_at_epoch_s: observed,
                outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                    gemini, 0,
                )),
            },
            boss_protocol::DriverQuotaEntry {
                driver: boss_protocol::DRIVER_SLUG_AGY_3P.into(),
                observed_at_epoch_s: observed,
                outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                    third_party,
                    0,
                )),
            },
        ],
        generated_at_epoch_s: Some(observed),
        ..Default::default()
    }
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
                .explicit_start(true)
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
fn past_reset_expires_without_a_minimum_probe_window() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let observed = now();
    record_exhaustion(&conn, "agy", "failed", &quota(Some(observed - 60)), observed - 3600).unwrap();
    assert_eq!(load_exhaustion(&conn).unwrap()["agy"].until_epoch_s, observed - 60);
    assert!(available_drivers(&conn, &["agy"], None).is_ok());
    assert!(!reserve_probe(&conn, "next", "agy").unwrap());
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
    assert_eq!(availability.blocked.len(), 6);
    assert!(
        availability
            .blocked
            .iter()
            .any(|entry| entry.driver == boss_protocol::DRIVER_SLUG_KIRO)
    );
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

fn driver_quota_snapshot(driver: &str, observed: i64, reset: Option<i64>) -> boss_protocol::DriverQuotaSnapshot {
    let limit = boss_protocol::DriverQuotaLimit::builder()
        .id("weekly-all-models")
        .label("Current week (all models)")
        .applies_to_dispatch(true)
        .used_percent(100.0)
        .window(boss_protocol::DriverQuotaWindow::Weekly)
        .maybe_resets_at_epoch_s(reset)
        .source("fixture")
        .build();
    boss_protocol::DriverQuotaSnapshot {
        entries: vec![boss_protocol::DriverQuotaEntry {
            driver: driver.into(),
            observed_at_epoch_s: observed,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                vec![limit],
                0,
            )),
        }],
        generated_at_epoch_s: Some(observed),
        ..Default::default()
    }
}

#[test]
fn quota_notice_allows_pinned_claude_review_members_while_steering_unpinned_allocation() {
    let (_dir, db) = open_db();
    // Exercise refusal-only behavior with the runtime quota hold disabled.
    db.set_review_quota_hold(false).unwrap();
    let observed = now();
    let ninety_eight_hours = observed + 98 * 3600;
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 34, 33, 33))
        .unwrap();
    assert!(
        db.record_quota_snapshot(
            &driver_quota_snapshot("claude", observed, Some(ninety_eight_hours)),
            observed
        )
        .unwrap()
    );

    let product = create_test_product(&db);
    // General unpinned allocation must still steer away from Claude.
    for i in 0..4 {
        let task = create_test_chore(&db, &product.id, format!("general chore {i}"));
        let exec = create_ready_chore_execution(&db, &task.id);
        let decision = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
        assert_ne!(
            decision.driver.as_deref(),
            Some("claude"),
            "general unpinned allocation must still avoid weekly-exhausted Claude"
        );
    }

    // Pre-merge collecting batch: pinned claude_reviewer stays on claude and dispatches.
    let root = create_test_chore_manual(&db, &product.id, "pre-merge review under quota notice");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(review_batch_input(&root.id), "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected new pre-merge batch");
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    let claude_leaf = members
        .iter()
        .find(|m| m.role == boss_protocol::ReviewBatchMemberRole::ClaudeReviewer)
        .unwrap();
    let claude_leaf_exec = claude_leaf.execution_id.as_deref().unwrap();
    assert_eq!(
        db.get_execution_driver_decision(claude_leaf_exec)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("claude"),
        "claude_reviewer must stay pinned to claude and never be re-routed"
    );
    assert_eq!(
        db.claim_execution_for_dispatch(claude_leaf_exec).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(claude_leaf_exec, "claude")
        .expect("QuotaRead must not block claude_reviewer at launch");

    // Advance leaves to reported so supervisor spawns pinned to claude.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'reported', terminal_at = '2026-12-04T00:00:00Z'
             WHERE batch_id = ?1",
            [&batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
            [&batch.id],
        )
        .unwrap();
    }
    let quorum = db.try_advance_review_batch_quorum(&batch.id).unwrap();
    assert_eq!(
        quorum,
        ReviewBatchQuorumOutcome::SupervisorDispatched,
        "expected supervisor dispatch, got {quorum:?}"
    );
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == boss_protocol::ReviewBatchMemberRole::Supervisor)
        .unwrap();
    let supervisor_exec = supervisor.execution_id.as_deref().unwrap();
    assert_eq!(supervisor.requested_driver, "claude");
    assert_eq!(
        db.get_execution_driver_decision(supervisor_exec)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("claude")
    );
    assert_eq!(
        db.claim_execution_for_dispatch(supervisor_exec).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(supervisor_exec, "claude")
        .expect("QuotaRead must not block supervisor at launch");

    // Post-merge review batch pinned to claude also dispatches.
    let post_root = create_test_chore_manual(&db, &product.id, "post-merge review under quota notice");
    let mut post_input = review_batch_input(&post_root.id);
    post_input.phase = boss_protocol::ReviewBatchPhase::PostMerge;
    post_input.merge_sha = Some("head-sha".into());
    post_input.pr_number = 43;
    post_input.pr_url = "https://github.com/example/repo/pull/43".into();
    let ReviewBatchDispatch::Created { batch: post_batch, .. } = db
        .create_post_merge_review_batch(post_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected post-merge batch");
    };
    let post_member = &db.review_batch_members(&post_batch.id).unwrap()[0];
    let post_exec = post_member.execution_id.as_deref().unwrap();
    assert_eq!(post_member.requested_driver, "claude");
    assert_eq!(
        db.claim_execution_for_dispatch(post_exec).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(post_exec, "claude")
        .expect("QuotaRead must not block post_merge_reviewer at launch");

    // pr_review_guide is also a review-pool member and must not be gated by QuotaRead.
    assert!(
        db.record_quota_snapshot(
            &driver_quota_snapshot("codex", observed, Some(ninety_eight_hours)),
            observed
        )
        .unwrap()
    );
    let guide_exec = db
        .create_pr_review_guide_execution("comparison_quota_notice", "https://github.com/example/repo")
        .unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&guide_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(&guide_exec.id, "codex")
        .expect("QuotaRead must not block pr_review_guide at launch");
}

#[test]
fn already_live_batches_stalled_on_quota_notice_unblock_on_next_sweep() {
    let (_dir, db) = open_db();
    // Exercise refusal-only behavior with the runtime quota hold disabled.
    db.set_review_quota_hold(false).unwrap();
    let observed = now();
    let ninety_eight_hours = observed + 98 * 3600;
    let product = create_test_product(&db);

    // 1. Live collecting pre-merge batch with claude_reviewer stalled on driver_quota.
    let collecting_root = create_test_chore_manual(&db, &product.id, "stalled collecting batch");
    let ReviewBatchDispatch::Created {
        batch: collecting_batch,
        ..
    } = db
        .create_pre_merge_review_batch(
            review_batch_input(&collecting_root.id),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected collecting batch");
    };
    let collecting_claude = db
        .review_batch_members(&collecting_batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == boss_protocol::ReviewBatchMemberRole::ClaudeReviewer)
        .unwrap()
        .execution_id
        .unwrap();

    // 2. Live supervising batch with supervisor stalled on driver_quota.
    let supervising_root = create_test_chore_manual(&db, &product.id, "stalled supervising batch");
    let mut sup_input = review_batch_input(&supervising_root.id);
    sup_input.pr_number = 44;
    sup_input.pr_url = "https://github.com/example/repo/pull/44".into();
    let ReviewBatchDispatch::Created {
        batch: supervising_batch,
        ..
    } = db
        .create_pre_merge_review_batch(sup_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected supervising batch");
    };
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'reported', terminal_at = '2026-12-04T00:00:00Z'
             WHERE batch_id = ?1",
            [&supervising_batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
            [&supervising_batch.id],
        )
        .unwrap();
    }
    assert_eq!(
        db.try_advance_review_batch_quorum(&supervising_batch.id).unwrap(),
        ReviewBatchQuorumOutcome::SupervisorDispatched
    );
    let supervisor_exec = db
        .review_batch_members(&supervising_batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == boss_protocol::ReviewBatchMemberRole::Supervisor)
        .unwrap()
        .execution_id
        .unwrap();

    // 3. Live post-merge batch stalled on driver_quota.
    let post_root = create_test_chore_manual(&db, &product.id, "stalled post-merge batch");
    let mut post_input = review_batch_input(&post_root.id);
    post_input.phase = boss_protocol::ReviewBatchPhase::PostMerge;
    post_input.merge_sha = Some("head-sha".into());
    post_input.pr_number = 45;
    post_input.pr_url = "https://github.com/example/repo/pull/45".into();
    let ReviewBatchDispatch::Created { batch: post_batch, .. } = db
        .create_post_merge_review_batch(post_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected post-merge batch");
    };
    let post_exec = db.review_batch_members(&post_batch.id).unwrap()[0]
        .execution_id
        .clone()
        .unwrap();

    // 4. Stalled pr_review_guide execution.
    let guide_exec = db
        .create_pr_review_guide_execution("comparison_stalled_sweep", "https://github.com/example/repo")
        .unwrap();

    // Seed pre-upgrade state: weekly QuotaRead active on claude + codex AND
    // all four review executions stamped with stale `driver_quota` holds.
    assert!(
        db.record_quota_snapshot(
            &driver_quota_snapshot("claude", observed, Some(ninety_eight_hours)),
            observed
        )
        .unwrap()
    );
    assert!(
        db.record_quota_snapshot(
            &driver_quota_snapshot("codex", observed, Some(ninety_eight_hours)),
            observed
        )
        .unwrap()
    );
    {
        let conn = db.connect().unwrap();
        let until_str = ninety_eight_hours.to_string();
        for exec_id in [&collecting_claude, &supervisor_exec, &post_exec, &guide_exec.id] {
            conn.execute(
                "UPDATE work_executions
                 SET dispatch_not_before = ?2,
                     dispatch_not_before_source = 'driver_quota',
                     dispatch_wait_reason = 'waiting for driver quota (claude)'
                 WHERE id = ?1",
                rusqlite::params![exec_id, until_str],
            )
            .unwrap();
        }
    }

    // Before sweep, stale holds block list_ready_executions.
    let ready_before: Vec<String> = db.list_ready_executions().unwrap().into_iter().map(|e| e.id).collect();
    for exec_id in [&collecting_claude, &supervisor_exec, &post_exec, &guide_exec.id] {
        assert!(
            !ready_before.contains(exec_id),
            "expected {exec_id} to be held before sweep"
        );
    }

    let outcome = db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(outcome.unblocked, 4);
    assert_eq!(outcome.parked, 0);
    assert!(outcome.should_kick_scheduler());

    for exec_id in [&collecting_claude, &supervisor_exec, &post_exec, &guide_exec.id] {
        let exec = db.get_execution(exec_id).unwrap();
        assert_eq!(exec.dispatch_not_before, None, "{exec_id} hold must be cleared");
        assert_eq!(exec.dispatch_wait_reason, None, "{exec_id} wait reason must be cleared");
        assert_eq!(
            db.claim_execution_for_dispatch(exec_id).unwrap(),
            DispatchClaimOutcome::Won,
            "{exec_id} must be claimable immediately after sweep"
        );
    }
    for (batch_id, role) in [
        (
            &collecting_batch.id,
            boss_protocol::ReviewBatchMemberRole::ClaudeReviewer,
        ),
        (&supervising_batch.id, boss_protocol::ReviewBatchMemberRole::Supervisor),
        (&post_batch.id, boss_protocol::ReviewBatchMemberRole::PostMergeReviewer),
    ] {
        let member = db
            .review_batch_members(batch_id)
            .unwrap()
            .into_iter()
            .find(|m| m.role == role)
            .unwrap();
        assert_eq!(member.requested_driver, "claude", "pin must remain intact");
    }
}

#[test]
fn hard_driver_refusal_parks_batch_releases_reservation_and_readmits_on_recovery() {
    let (_dir, db) = open_db();
    // Exercise refusal-only behavior with the runtime quota hold disabled.
    db.set_review_quota_hold(false).unwrap();
    let db = db.with_review_pool_size(4);
    let observed = now();
    let ninety_eight_hours = observed + 98 * 3600;
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 34, 33, 33))
        .unwrap();
    // Active weekly QuotaRead on claude must not block reviews, and must be
    // preserved for general allocation after review refusal recovers.
    assert!(
        db.record_quota_snapshot(
            &driver_quota_snapshot("claude", observed, Some(ninety_eight_hours)),
            observed
        )
        .unwrap()
    );

    let product = create_test_product(&db);
    let root1 = create_test_chore_manual(&db, &product.id, "batch 1 hits hard refusal");
    let root2 = create_test_chore_manual(&db, &product.id, "batch 2 waits on pool capacity");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/42', pr_head_sha = 'head-sha'
             WHERE id = ?1",
            [&root1.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/46', pr_head_sha = 'head-sha'
             WHERE id = ?1",
            [&root2.id],
        )
        .unwrap();
    }
    let ReviewBatchDispatch::Created { batch: batch1, .. } = db
        .create_pre_merge_review_batch_for_pool(review_batch_input(&root1.id), "https://github.com/example/repo", 4)
        .unwrap()
    else {
        panic!("expected batch 1 admission");
    };
    assert_eq!(db.review_pool_reserved_units().unwrap(), (4, 0));

    let mut input2 = review_batch_input(&root2.id);
    input2.pr_number = 46;
    input2.pr_url = "https://github.com/example/repo/pull/46".into();
    assert!(
        matches!(
            db.create_pre_merge_review_batch_for_pool(input2.clone(), "https://github.com/example/repo", 4)
                .unwrap(),
            ReviewBatchDispatch::AdmissionDeferred
        ),
        "batch 2 must be deferred while batch 1 holds all 4 pool reservation units"
    );

    // Mark codex and agy leaves reported so only claude_reviewer remains.
    let members1 = db.review_batch_members(&batch1.id).unwrap();
    let claude_exec_id = members1
        .iter()
        .find(|m| m.role == boss_protocol::ReviewBatchMemberRole::ClaudeReviewer)
        .unwrap()
        .execution_id
        .clone()
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'reported', terminal_at = '2026-12-04T00:00:00Z'
             WHERE batch_id = ?1 AND role != 'claude_reviewer'",
            [&batch1.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE id IN (
                 SELECT execution_id FROM pr_review_batch_members
                 WHERE batch_id = ?1 AND role != 'claude_reviewer'
             )",
            [&batch1.id],
        )
        .unwrap();
    }

    // Ordinary non-refusal error must not park the batch.
    assert_eq!(
        db.park_review_batch_if_hard_driver_refusal(&claude_exec_id, "claude", "transient EOF", observed)
            .unwrap(),
        None
    );

    // Hard refusal (credits exhausted) parks batch 1 and releases its reservation.
    let outcome = db
        .park_review_batch_if_hard_driver_refusal(
            &claude_exec_id,
            "claude",
            "API Error: 402 billing_error: Your credit balance is too low",
            observed,
        )
        .unwrap()
        .expect("credits exhaustion must park batch");
    assert_eq!(outcome.parked, 1);

    let parked_batch1 = db.review_batch(&batch1.id).unwrap().unwrap();
    let park_reason = parked_batch1
        .quota_parked_reason
        .as_deref()
        .expect("parked batch must carry visible reason");
    assert!(
        park_reason.starts_with("waiting for reviewer driver: claude:"),
        "unexpected park reason: {park_reason}"
    );
    assert!(
        park_reason.to_ascii_lowercase().contains("credit balance"),
        "park reason must preserve driver refusal detail: {park_reason}"
    );
    let parked_until = parked_batch1.quota_parked_until.expect("parked_until must be set");
    assert!(
        parked_until < ninety_eight_hours,
        "hard refusal reprobe window ({parked_until}) must not be stretched to the 98h QuotaRead window ({ninety_eight_hours})"
    );

    // Reservation released, execution blocked from claiming/listing, batch not reaped.
    assert_eq!(db.review_pool_reserved_units().unwrap(), (0, 0));
    assert!(
        !db.list_ready_executions()
            .unwrap()
            .iter()
            .any(|e| e.id == claude_exec_id),
        "parked batch member must not appear in list_ready_executions"
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&claude_exec_id).unwrap(),
        DispatchClaimOutcome::Rejected,
        "parked batch member must not be claimable"
    );
    assert!(
        db.reap_inert_review_batches(0).unwrap().is_empty(),
        "parked batch must not be reaped as inert"
    );

    // Runtime wait surfaces the parked reason cleanly on the PR card.
    let runtime1 = db.get_task_runtime(&root1.id).unwrap();
    assert_eq!(runtime1.dispatch_wait_reason.as_deref(), Some("driver_quota"));
    assert_eq!(runtime1.dispatch_wait_label.as_deref(), Some(park_reason));

    // Because batch 1 released its reservation, batch 2 can now be admitted!
    let ReviewBatchDispatch::Created { batch: batch2, .. } = db
        .create_pre_merge_review_batch_for_pool(input2, "https://github.com/example/repo", 4)
        .unwrap()
    else {
        panic!("batch 2 must admit once batch 1 released its reservation");
    };
    assert_eq!(db.review_pool_reserved_units().unwrap(), (4, 0));

    // Even if claude recovers while batch 2 fills the pool, batch 1 stays parked
    // until reservation capacity is free.
    assert!(db.clear_driver_refusal("claude").unwrap());
    let blocked_by_cap = db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(blocked_by_cap.readmitted, 0);
    assert!(
        db.review_batch(&batch1.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_some()
    );

    // Complete batch 2 to free pool capacity; batch 1 re-admits immediately.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            [&batch2.id],
        )
        .unwrap();
    }
    let readmit = db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(readmit.readmitted, 1);
    assert!(readmit.should_kick_scheduler());

    let resumed_batch1 = db.review_batch(&batch1.id).unwrap().unwrap();
    assert_eq!(resumed_batch1.quota_parked_reason, None);
    assert_eq!(resumed_batch1.quota_parked_until, None);
    assert_eq!(db.review_pool_reserved_units().unwrap(), (4, 0));
    assert_eq!(
        db.claim_execution_for_dispatch(&claude_exec_id).unwrap(),
        DispatchClaimOutcome::Won
    );

    // Weekly QuotaRead must still steer general unpinned allocation away from claude.
    let general_task = create_test_chore(&db, &product.id, "general chore after refusal recovery");
    let general_exec = create_ready_chore_execution(&db, &general_task.id);
    assert_ne!(
        db.get_execution_driver_decision(&general_exec.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("claude"),
        "clearing review refusal must keep weekly QuotaRead active for general allocation"
    );
}

#[test]
fn hard_auth_refusal_reprobes_after_expiry_without_clearing_weekly_quota_notice() {
    let (_dir, db) = open_db();
    // Exercise refusal-only behavior with the runtime quota hold disabled.
    db.set_review_quota_hold(false).unwrap();
    let observed = now();
    let ninety_eight_hours = observed + 98 * 3600;
    assert!(
        db.record_quota_snapshot(
            &driver_quota_snapshot("claude", observed, Some(ninety_eight_hours)),
            observed
        )
        .unwrap()
    );
    let product = create_test_product(&db);
    let post_root = create_test_chore_manual(&db, &product.id, "post-merge auth refusal");
    let mut post_input = review_batch_input(&post_root.id);
    post_input.phase = boss_protocol::ReviewBatchPhase::PostMerge;
    post_input.merge_sha = Some("head-sha".into());
    post_input.pr_number = 47;
    post_input.pr_url = "https://github.com/example/repo/pull/47".into();
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_post_merge_review_batch(post_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected post-merge batch");
    };
    let exec_id = db.review_batch_members(&batch.id).unwrap()[0]
        .execution_id
        .clone()
        .unwrap();

    let parked = db
        .park_review_batch_if_hard_driver_refusal(
            &exec_id,
            "claude",
            "authentication_error: invalid x-api-key (401 Unauthorized)",
            observed,
        )
        .unwrap()
        .expect("auth failure must park post-merge batch");
    assert_eq!(parked.parked, 1);
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .unwrap()
            .starts_with("waiting for reviewer driver: claude:")
    );

    // Expire only the refusal reprobe window while the 98h QuotaRead stays active.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE metadata SET value = json_set(value, '$.claude.refusal_until_epoch_s', ?1)
             WHERE key = 'driver_exhaustion'",
            [observed - 1],
        )
        .unwrap();
    }

    let readmit = db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(readmit.readmitted, 1);
    assert_eq!(
        db.claim_execution_for_dispatch(&exec_id).unwrap(),
        DispatchClaimOutcome::Won
    );
    // Refusal probe is reserved, and weekly QuotaRead is untouched.
    let exhaustion = db.list_driver_exhaustion().unwrap();
    assert_eq!(
        exhaustion["claude"].refusal_probe_execution_id.as_deref(),
        Some(exec_id.as_str())
    );
    assert_eq!(exhaustion["claude"].until_epoch_s, ninety_eight_hours);
}

/// The configured split from the reported incident: Codex 60, Kiro 30,
/// Antigravity (Claude) 10, every other share 0.
fn incident_split() -> boss_protocol::DriverTrafficSplit {
    boss_protocol::DriverTrafficSplit {
        claude: 0,
        codex: 60,
        grok: 0,
        agy: 0,
        agy_3p: 10,
        kiro: 30,
    }
}

fn incident_gemini_refusal(reset: i64) -> ProviderLimitSignal {
    ProviderLimitSignal {
        kind: ProviderLimitKind::QuotaExhausted,
        provider_message:
            "transport error (ResourceExhausted, HTTP 429): Individual quota reached. Resets in 46h31m1s.".into(),
        reset_epoch_s: Some(reset),
        retry_after_secs: None,
    }
}

fn assert_driver_held(db: &WorkDb, driver: &str, until: i64) {
    let conn = db.connect().unwrap();
    let err = available_drivers(&conn, &[driver], None).unwrap_err();
    assert_eq!(
        err.downcast_ref::<DriverAllocationWait>().unwrap().until_epoch_s,
        until,
        "{driver} must stay held on its own exhausted bucket",
    );
}

fn assert_driver_available(db: &WorkDb, driver: &str) {
    let conn = db.connect().unwrap();
    assert_eq!(
        available_drivers(&conn, &[driver], None).unwrap().available,
        vec![driver]
    );
}

#[test]
fn agy_failed_run_gemini_exhaustion_leaves_agy_3p_in_effective_routing() {
    let (_dir, db) = open_db();
    let observed = now();
    let reset = observed + 46 * 3600;
    db.set_driver_traffic_split(incident_split()).unwrap();
    {
        let conn = db.connect().unwrap();
        record_exhaustion(
            &conn,
            boss_protocol::DRIVER_SLUG_AGY,
            "agy-gemini-run",
            &incident_gemini_refusal(reset),
            observed,
        )
        .unwrap();
    }

    assert_driver_held(&db, boss_protocol::DRIVER_SLUG_AGY, reset);
    assert_driver_available(&db, boss_protocol::DRIVER_SLUG_AGY_3P);

    let availability = db.driver_availability().unwrap();
    let effective = availability.effective.unwrap();
    assert_eq!(
        (effective.codex, effective.kiro, effective.agy_3p, effective.agy),
        (60, 30, 10, 0),
        "an agy Gemini hold must not remove agy-3p from effective routing",
    );
    assert!(
        availability
            .blocked
            .iter()
            .all(|block| block.driver != boss_protocol::DRIVER_SLUG_AGY_3P),
        "{:?}",
        availability.blocked,
    );
    assert!(
        availability
            .exclusions
            .iter()
            .any(|line| line.starts_with("agy excluded: quota exhausted until ")),
        "{:?}",
        availability.exclusions,
    );
    assert!(
        !availability
            .exclusions
            .iter()
            .any(|line| line.starts_with("agy-3p excluded")),
        "{:?}",
        availability.exclusions,
    );
}

#[test]
fn agy_3p_failed_run_exhaustion_leaves_agy_in_effective_routing() {
    let (_dir, db) = open_db();
    let observed = now();
    let reset = observed + 3600;
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::with_agy_3p(0, 0, 0, 50, 50))
        .unwrap();
    {
        let conn = db.connect().unwrap();
        record_exhaustion(
            &conn,
            boss_protocol::DRIVER_SLUG_AGY_3P,
            "agy-3p-claude-run",
            &quota(Some(reset)),
            observed,
        )
        .unwrap();
    }

    assert_driver_held(&db, boss_protocol::DRIVER_SLUG_AGY_3P, reset);
    assert_driver_available(&db, boss_protocol::DRIVER_SLUG_AGY);

    let availability = db.driver_availability().unwrap();
    let effective = availability.effective.unwrap();
    assert_eq!((effective.agy, effective.agy_3p), (100, 0));
    assert!(
        availability
            .exclusions
            .iter()
            .any(|line| line.starts_with("agy-3p excluded: quota exhausted until ")),
        "{:?}",
        availability.exclusions,
    );
}

#[test]
fn pinned_zero_share_agy_3p_run_dispatches_while_agy_gemini_bucket_is_exhausted() {
    let (_dir, db) = open_db();
    let observed = now();
    let reset = observed + 3600;
    assert_eq!(
        db.get_driver_traffic_split().unwrap().agy_3p,
        0,
        "agy-3p starts at 0% share",
    );
    let snapshot = agy_fanout_snapshot(
        observed,
        vec![agy_limit("gemini-weekly", "Gemini Models", 100.0, reset, true)],
        vec![agy_limit("3p-weekly", "Claude and GPT models", 71.3, reset, true)],
    );
    assert!(db.record_quota_snapshot(&snapshot, observed).unwrap());
    assert_driver_held(&db, boss_protocol::DRIVER_SLUG_AGY, reset);

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "pinned agy-3p during agy hold");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy-3p' WHERE id=?1", [&chore.id])
        .unwrap();
    let exec = create_ready_chore_execution(&db, &chore.id);
    let loaded = db.get_execution(&exec.id).unwrap();
    assert!(
        loaded.dispatch_not_before.is_none(),
        "a pinned agy-3p execution must not park on the agy Gemini hold: {:?}",
        loaded.dispatch_wait_reason,
    );
    assert_eq!(
        db.get_execution_driver_decision(&exec.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some(boss_protocol::DRIVER_SLUG_AGY_3P),
    );
}

#[test]
fn agy_usage_3p_window_exhaustion_withholds_agy_3p_without_blocking_agy() {
    let (_dir, db) = open_db();
    let observed = now();
    let reset = observed + 1800;
    let snapshot = agy_fanout_snapshot(
        observed,
        vec![agy_limit("gemini-weekly", "Gemini Models", 10.0, reset, true)],
        vec![agy_limit("3p-5h", "Claude and GPT models", 100.0, reset, true)],
    );
    assert!(db.record_quota_snapshot(&snapshot, observed).unwrap());

    let entries = db.list_driver_exhaustion().unwrap();
    assert!(!entries.contains_key(boss_protocol::DRIVER_SLUG_AGY));
    assert_eq!(entries[boss_protocol::DRIVER_SLUG_AGY_3P].until_epoch_s, reset);

    {
        let conn = db.connect().unwrap();
        assert_eq!(
            available_drivers(&conn, &[boss_protocol::DRIVER_SLUG_AGY], None)
                .unwrap()
                .available,
            vec![boss_protocol::DRIVER_SLUG_AGY],
        );
        let err = available_drivers(&conn, &[boss_protocol::DRIVER_SLUG_AGY_3P], None).unwrap_err();
        assert_eq!(err.downcast_ref::<DriverAllocationWait>().unwrap().until_epoch_s, reset);
    }

    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::with_agy_3p(0, 0, 0, 50, 50))
        .unwrap();
    let availability = db.driver_availability().unwrap();
    assert_eq!(availability.effective.unwrap().agy, 100);
    assert_eq!(availability.effective.unwrap().agy_3p, 0);

    let recovered = observed + 10;
    let healthy = agy_fanout_snapshot(
        recovered,
        vec![agy_limit("gemini-weekly", "Gemini Models", 10.0, reset, true)],
        vec![agy_limit("3p-5h", "Claude and GPT models", 25.0, reset, true)],
    );
    assert!(db.record_quota_snapshot(&healthy, recovered).unwrap());
    let conn = db.connect().unwrap();
    assert_eq!(
        available_drivers(&conn, &[boss_protocol::DRIVER_SLUG_AGY_3P], None)
            .unwrap()
            .available,
        vec![boss_protocol::DRIVER_SLUG_AGY_3P],
    );
}

#[test]
fn gemini_exhaustion_does_not_write_an_agy_3p_quota_read_hold() {
    let (_dir, db) = open_db();
    let observed = now();
    let reset = observed + 3600;
    let snapshot = agy_fanout_snapshot(
        observed,
        vec![agy_limit("gemini-weekly", "Gemini Models", 100.0, reset, true)],
        vec![agy_limit("3p-weekly", "Claude and GPT models", 10.0, reset, true)],
    );
    assert!(db.record_quota_snapshot(&snapshot, observed).unwrap());
    let entries = db.list_driver_exhaustion().unwrap();
    assert_eq!(entries[boss_protocol::DRIVER_SLUG_AGY].until_epoch_s, reset);
    assert!(
        !entries.contains_key(boss_protocol::DRIVER_SLUG_AGY_3P),
        "gemini windows must not create an agy-3p quota-read hold"
    );
    assert_driver_held(&db, boss_protocol::DRIVER_SLUG_AGY, reset);
    assert_driver_available(&db, boss_protocol::DRIVER_SLUG_AGY_3P);
}

#[test]
fn healthy_read_clears_only_its_own_slug_quota_read_hold() {
    let (_dir, db) = open_db();
    let observed = now();
    let reset = observed + 7200;
    let both_exhausted = agy_fanout_snapshot(
        observed,
        vec![agy_limit("gemini-weekly", "Gemini Models", 100.0, reset, true)],
        vec![agy_limit("3p-weekly", "Claude and GPT models", 100.0, reset, true)],
    );
    assert!(db.record_quota_snapshot(&both_exhausted, observed).unwrap());
    assert_eq!(
        db.list_driver_exhaustion().unwrap()[boss_protocol::DRIVER_SLUG_AGY].until_epoch_s,
        reset
    );
    assert_eq!(
        db.list_driver_exhaustion().unwrap()[boss_protocol::DRIVER_SLUG_AGY_3P].until_epoch_s,
        reset
    );

    let recovered = observed + 10;
    let healthy_agy = agy_fanout_snapshot(
        recovered,
        vec![agy_limit("gemini-weekly", "Gemini Models", 12.0, reset, true)],
        vec![agy_limit("3p-weekly", "Claude and GPT models", 100.0, reset, true)],
    );
    assert!(db.record_quota_snapshot(&healthy_agy, recovered).unwrap());
    let entries = db.list_driver_exhaustion().unwrap();
    assert!(
        !entries.contains_key(boss_protocol::DRIVER_SLUG_AGY),
        "healthy agy windows clear only the agy quota-read hold"
    );
    assert_eq!(entries[boss_protocol::DRIVER_SLUG_AGY_3P].until_epoch_s, reset);

    let later = recovered + 10;
    let healthy_third_party = agy_fanout_snapshot(
        later,
        vec![agy_limit("gemini-weekly", "Gemini Models", 12.0, reset, true)],
        vec![agy_limit("3p-weekly", "Claude and GPT models", 8.0, reset, true)],
    );
    assert!(db.record_quota_snapshot(&healthy_third_party, later).unwrap());
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
}

#[test]
fn expired_agy_hold_does_not_serialize_or_clear_on_agy_3p_claims() {
    let (_dir, db) = open_db();
    let expired_at = now() - 60;
    {
        let conn = db.connect().unwrap();
        record_exhaustion(
            &conn,
            boss_protocol::DRIVER_SLUG_AGY,
            "prior-agy",
            &quota(None),
            expired_at - 3600,
        )
        .unwrap();
        conn.execute(
            "UPDATE metadata SET value=json_set(value, '$.agy.until_epoch_s', ?1, '$.agy.refusal_until_epoch_s', ?1) WHERE key='driver_exhaustion'",
            [expired_at],
        )
        .unwrap();
    }
    let before = db.list_driver_exhaustion().unwrap();
    let original_agy = before
        .get(boss_protocol::DRIVER_SLUG_AGY)
        .expect("expired agy hold must be present")
        .clone();
    assert!(!before.contains_key(boss_protocol::DRIVER_SLUG_AGY_3P));
    assert_eq!(original_agy.until_epoch_s, expired_at);
    assert_eq!(original_agy.refusal_until_epoch_s, Some(expired_at));
    assert_eq!(original_agy.probe_execution_id, None);
    assert_eq!(original_agy.refusal_probe_execution_id, None);

    let product = create_test_product(&db);
    let task_one = create_test_chore(&db, &product.id, "pinned agy-3p claim one");
    let task_two = create_test_chore(&db, &product.id, "pinned agy-3p claim two");
    let task_three = create_test_chore(&db, &product.id, "pinned agy-3p claim three");
    let task_four = create_test_chore(&db, &product.id, "pinned agy-3p claim four");
    {
        let conn = db.connect().unwrap();
        for task_id in [&task_one.id, &task_two.id, &task_three.id, &task_four.id] {
            conn.execute("UPDATE tasks SET driver='agy-3p' WHERE id=?1", [task_id])
                .unwrap();
        }
    }
    let first = create_ready_chore_execution(&db, &task_one.id);
    let second = create_ready_chore_execution(&db, &task_two.id);
    let third = create_ready_chore_execution(&db, &task_three.id);
    let fourth = create_ready_chore_execution(&db, &task_four.id);

    // First pinned agy-3p claim wins without reserving or clearing the expired agy hold.
    assert_eq!(
        db.claim_execution_for_dispatch(&first.id).unwrap(),
        DispatchClaimOutcome::Won,
    );
    db.check_provider_before_launch(&first.id, boss_protocol::DRIVER_SLUG_AGY_3P)
        .expect("agy-3p must pass launch recheck when inherited agy hold is expired");
    let after_first = db.list_driver_exhaustion().unwrap();
    assert!(!after_first.contains_key(boss_protocol::DRIVER_SLUG_AGY_3P));
    assert_eq!(after_first[boss_protocol::DRIVER_SLUG_AGY], original_agy);

    // After the first agy-3p execution has launched, two further agy-3p claims
    // both win immediately without waiting or re-arming the expired agy hold.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', started_at='2026-12-06T00:00:00Z' WHERE id=?1",
            [&first.id],
        )
        .unwrap();
    for exec in [&second, &third] {
        assert_eq!(
            db.claim_execution_for_dispatch(&exec.id).unwrap(),
            DispatchClaimOutcome::Won,
            "expired agy hold must not serialize subsequent agy-3p claims",
        );
        db.check_provider_before_launch(&exec.id, boss_protocol::DRIVER_SLUG_AGY_3P)
            .expect("subsequent agy-3p claims must pass launch recheck without waiting");
    }
    assert_eq!(
        db.list_driver_exhaustion().unwrap()[boss_protocol::DRIVER_SLUG_AGY],
        original_agy,
    );

    // Review-probe reservation and clear_own_probe for agy-3p also leave the
    // expired agy general and refusal fields completely untouched.
    {
        let conn = db.connect().unwrap();
        assert!(
            !reserve_review_probe(&conn, &second.id, boss_protocol::DRIVER_SLUG_AGY_3P).unwrap(),
            "agy-3p must not reserve a review probe on an inherited agy refusal",
        );
        clear_own_probe(&conn, boss_protocol::DRIVER_SLUG_AGY_3P, &first.id).unwrap();
    }
    assert_eq!(
        db.list_driver_exhaustion().unwrap()[boss_protocol::DRIVER_SLUG_AGY],
        original_agy,
    );

    // An agy-owned claim reserves the agy probe, leaves agy-3p claimable
    // while in-flight, and clears the agy entry when its own probe exits.
    let agy_task = create_test_chore(&db, &product.id, "pinned agy probe");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&agy_task.id])
        .unwrap();
    let agy_exec = create_ready_chore_execution(&db, &agy_task.id);
    assert_eq!(
        db.claim_execution_for_dispatch(&agy_exec.id).unwrap(),
        DispatchClaimOutcome::Won,
    );
    let agy_owned = &db.list_driver_exhaustion().unwrap()[boss_protocol::DRIVER_SLUG_AGY];
    assert_eq!(agy_owned.probe_execution_id.as_deref(), Some(agy_exec.id.as_str()));
    assert!(agy_owned.until_epoch_s > now());

    // The agy-owned probe tests only the Gemini bucket, so agy-3p is not gated by it.
    assert_eq!(
        db.claim_execution_for_dispatch(&fourth.id).unwrap(),
        DispatchClaimOutcome::Won,
        "an in-flight agy probe must not gate agy-3p",
    );
    db.check_provider_before_launch(&fourth.id, boss_protocol::DRIVER_SLUG_AGY_3P)
        .expect("agy-3p must pass launch recheck while an agy-owned probe is in-flight");

    clear_own_probe(&db.connect().unwrap(), boss_protocol::DRIVER_SLUG_AGY, &agy_exec.id).unwrap();
    assert!(
        !db.list_driver_exhaustion()
            .unwrap()
            .contains_key(boss_protocol::DRIVER_SLUG_AGY)
    );
}

#[test]
fn each_antigravity_slug_is_held_until_its_own_bucket_resets() {
    let (_dir, db) = open_db();
    let observed = now();
    let shorter_3p_reset = observed + 600;
    let longer_agy_reset = observed + 3600;
    let snapshot = agy_fanout_snapshot(
        observed,
        vec![agy_limit(
            "gemini-weekly",
            "Gemini Models",
            100.0,
            longer_agy_reset,
            true,
        )],
        vec![agy_limit(
            "3p-5h",
            "Claude and GPT models",
            100.0,
            shorter_3p_reset,
            true,
        )],
    );
    assert!(db.record_quota_snapshot(&snapshot, observed).unwrap());

    assert_driver_held(&db, boss_protocol::DRIVER_SLUG_AGY, longer_agy_reset);
    assert_driver_held(&db, boss_protocol::DRIVER_SLUG_AGY_3P, shorter_3p_reset);

    let availability = db.driver_availability().unwrap();
    for (driver, until) in [
        (boss_protocol::DRIVER_SLUG_AGY, longer_agy_reset),
        (boss_protocol::DRIVER_SLUG_AGY_3P, shorter_3p_reset),
    ] {
        let expected = format!(
            "{driver} excluded: quota exhausted until {}",
            boss_engine_utils::iso8601::format_epoch_iso8601(until)
        );
        assert!(
            availability.exclusions.contains(&expected),
            "presentation exclusion must match dispatch's own-bucket deadline: {:?}",
            availability.exclusions,
        );
    }
}

#[path = "review_quota_hold_tests.rs"]
mod review_quota_hold_tests;

#[path = "cli_admission_wait_tests.rs"]
mod cli_admission_wait_tests;

#[test]
fn kiro_credit_throttle_holds_pins_and_reroutes_allocated_work() {
    use boss_engine_driver::{AgentDriver, kiro::KiroDriver};

    for (hint, wait) in [
        (Some(3_600_000), 3600),
        (Some(300_000), 300),
        (None, DRIVER_REPROBE_SECS),
    ] {
        for pinned in [false, true] {
            let (_dir, db) = open_db();
            db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit {
                kiro: 100,
                ..boss_protocol::DriverTrafficSplit::new(0, 0, 0, 0)
            })
            .unwrap();
            let product = create_test_product(&db);
            let task = create_test_chore(&db, &product.id, "Kiro throttle");
            if pinned {
                db.connect()
                    .unwrap()
                    .execute("UPDATE tasks SET driver='kiro' WHERE id=?1", [&task.id])
                    .unwrap();
            }
            let exec = create_ready_chore_execution(&db, &task.id);
            assert_eq!(
                db.get_execution_driver_decision(&exec.id)
                    .unwrap()
                    .unwrap()
                    .driver
                    .as_deref(),
                Some("kiro")
            );
            db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit {
                codex: 50,
                kiro: 50,
                ..boss_protocol::DriverTrafficSplit::new(0, 0, 0, 0)
            })
            .unwrap();
            let observed = now();
            let hint = hint.map(|ms| format!(", retryAfterHintMs: {ms}")).unwrap_or_default();
            let raw = format!(
                "[ACPEventAdapter] warning\nhooks.trigger.sessionEndSemanticsChanged\nHTTP 429 ThrottlingException: ClientThrottleError: Too many requests, reason: CREDIT_CONSUMPTION_RATE_EXCEEDED{hint}"
            );
            let signal = KiroDriver::default().extract_provider_limit(&raw, observed).unwrap();
            let resumed = db
                .requeue_provider_limit(&exec.id, "kiro", &signal, observed, &signal.provider_message)
                .unwrap()
                .successor()
                .unwrap();
            let until = observed + wait;
            let exhaustion = db.list_driver_exhaustion().unwrap();
            assert_eq!(exhaustion["kiro"].until_epoch_s, until);
            assert_eq!(exhaustion["kiro"].reset_reported, !hint.is_empty());
            assert_driver_held(&db, "kiro", until);
            let availability = db.driver_availability().unwrap();
            assert_eq!(availability.effective.unwrap().kiro, 0);
            assert!(availability.blocked.iter().any(|block| block.driver == "kiro"));
            assert!(
                db.get_execution(&exec.id)
                    .unwrap()
                    .last_error
                    .unwrap()
                    .starts_with("HTTP 429")
            );
            assert_eq!(resumed.transient_failure_count, exec.transient_failure_count);
            if pinned {
                assert_eq!(resumed.dispatch_not_before.as_deref(), Some(until.to_string().as_str()));
                assert_eq!(
                    db.claim_execution_for_dispatch(&resumed.id).unwrap(),
                    DispatchClaimOutcome::Rejected
                );
            } else {
                assert_eq!(
                    db.get_execution_driver_decision(&resumed.id)
                        .unwrap()
                        .unwrap()
                        .driver
                        .as_deref(),
                    Some("codex")
                );
                assert_eq!(
                    db.claim_execution_for_dispatch(&resumed.id).unwrap(),
                    DispatchClaimOutcome::Won
                );
            }
        }
    }
}

#[test]
fn fresh_exhaustion_with_a_stale_reset_still_blocks_dispatch() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let observed = now();
    record_exhaustion(&conn, "agy", "failed", &quota(Some(observed - 60)), observed).unwrap();
    let entry = &load_exhaustion(&conn).unwrap()["agy"];
    assert_eq!(entry.until_epoch_s, observed + DRIVER_REPROBE_SECS);
    assert!(!entry.reset_reported);
    assert!(
        available_drivers(&conn, &["agy"], None)
            .unwrap_err()
            .is::<DriverAllocationWait>()
    );
}

#[test]
fn short_known_resets_expire_for_run_and_review_refusals() {
    for hard_refusal in [false, true] {
        let (_dir, db) = open_db();
        db.set_review_quota_hold(false).unwrap();
        let conn = db.connect().unwrap();
        let reset = now() - 1;
        let observed = reset - 60;
        if hard_refusal {
            record_hard_driver_refusal_in(
                &conn,
                "agy",
                "failed",
                &boss_engine_driver::HardDriverRefusal {
                    reason: "quota exhausted".into(),
                    reset_epoch_s: Some(reset),
                },
                observed,
            )
            .unwrap();
        } else {
            record_exhaustion(&conn, "agy", "failed", &quota(Some(reset)), observed).unwrap();
        }
        let entry = &load_exhaustion(&conn).unwrap()["agy"];
        assert_eq!(entry.until_epoch_s, reset);
        assert_eq!(entry.active_refusal_until(), Some(reset));
        assert!(!reserve_probe(&conn, "next", "agy").unwrap());
        assert!(!reserve_review_probe(&conn, "next-review", "agy").unwrap());
        assert_eq!(available_drivers(&conn, &["agy"], None).unwrap().available, vec!["agy"]);
        assert_eq!(
            available_drivers_for_review_pool(&conn, &["agy"], None)
                .unwrap()
                .available,
            vec!["agy"]
        );
    }
}

#[test]
fn clearing_live_refusal_requires_ownership_and_restores_quota_hold() {
    let (_dir, db) = open_db();
    let observed = now();
    db.record_quota_snapshot(
        &quota_snapshot(observed, &[(100.0, Some(observed + 1000), true)]),
        observed,
    )
    .unwrap();
    let prior = db.list_driver_exhaustion().unwrap()["agy"].clone();
    db.record_live_provider_refusal("agy", "owner", "live credit refusal", observed + 300, observed)
        .unwrap();
    db.clear_live_provider_refusal("agy", "another-execution").unwrap();
    assert!(
        db.list_driver_exhaustion().unwrap()["agy"]
            .effective_refusal_message()
            .contains("live credit refusal")
    );
    db.clear_live_provider_refusal("agy", "owner").unwrap();
    let restored = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(restored.source, DriverExhaustionSource::QuotaRead);
    assert_eq!(restored.until_epoch_s, prior.until_epoch_s);
    assert_eq!(restored.provider_message, prior.provider_message);
}

#[test]
fn driver_auth_failure_persists_preserves_failed_since_and_never_auto_expires() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit {
        claude: 50,
        codex: 50,
        grok: 0,
        kiro: 0,
        agy: 0,
        agy_3p: 0,
    })
    .unwrap();

    // Record an auth failure with a very old timestamp (years in the past) to prove
    // timer expiry never clears auth failures.
    let ancient = 1_000;
    let first = db
        .record_driver_auth_failure(
            &boss_engine_driver::DriverAuthFailure::new(
                "claude",
                "401 authentication_error: Bearer sk-ant-secret-token-9999",
            ),
            ancient,
        )
        .unwrap();
    assert_eq!(first.driver, "claude");
    assert_eq!(first.failed_since_epoch_s, ancient);
    assert_eq!(first.last_checked_epoch_s, ancient);
    assert!(!first.reason.contains("sk-ant-secret"), "{}", first.reason);

    // Repeated failure preserves `failed_since_epoch_s` and updates `last_checked_epoch_s`.
    let later = 5_000;
    let second = db
        .record_driver_auth_failure_if_detected("claude", "Error: Not logged in. Please run /login", later)
        .unwrap()
        .expect("claude auth failure detected");
    assert_eq!(second.failed_since_epoch_s, ancient);
    assert_eq!(second.last_checked_epoch_s, later);
    assert!(second.reason.contains("Not logged in"), "{}", second.reason);

    // Non-auth error is ignored by the detector.
    assert!(
        db.record_driver_auth_failure_if_detected("codex", "503 service unavailable", later)
            .unwrap()
            .is_none()
    );

    // DriverAvailability excludes claude and renormalises effective split to codex.
    let availability = db.driver_availability().unwrap();
    assert!(!availability.all_unavailable);
    assert_eq!(
        availability.effective,
        Some(boss_protocol::DriverTrafficSplit {
            claude: 0,
            codex: 100,
            grok: 0,
            kiro: 0,
            agy: 0,
            agy_3p: 0,
        })
    );
    assert_eq!(availability.auth_failures.len(), 1);
    assert_eq!(availability.auth_failures[0].driver, "claude");
    assert!(
        availability
            .exclusions
            .iter()
            .any(|e| e.contains("claude excluded: authentication failed")),
        "{:?}",
        availability.exclusions
    );

    // Both `available_drivers` and `available_drivers_for_review_pool` exclude claude
    // even with a probe owner and even though `ancient` is far in the past.
    {
        let conn = db.connect().unwrap();
        let general = available_drivers(&conn, &["claude", "codex"], Some("probe-1")).unwrap();
        assert_eq!(general.available, vec!["codex"]);
        assert_eq!(general.exhausted, vec!["claude"]);
        assert!(available_drivers(&conn, &["claude"], Some("probe-1")).is_err());

        let review = available_drivers_for_review_pool(&conn, &["claude", "codex"], Some("probe-1")).unwrap();
        assert_eq!(review.available, vec!["codex"]);
        assert_eq!(review.exhausted, vec!["claude"]);
        assert!(available_drivers_for_review_pool(&conn, &["claude"], Some("probe-1")).is_err());
    }

    // `clear_driver_refusal` must not clear auth failures.
    assert!(!db.clear_driver_refusal("claude").unwrap());
    assert!(db.list_driver_auth_failures().unwrap().contains_key("claude"));

    // Blocking all funded drivers makes `all_unavailable = true`.
    db.record_driver_auth_failure_if_detected("codex", "Not authenticated: please run codex login", later)
        .unwrap()
        .expect("codex auth failure detected");
    let all_down = db.driver_availability().unwrap();
    assert!(all_down.all_unavailable);
    assert_eq!(all_down.effective, None);
    assert_eq!(all_down.auth_failures.len(), 2);
}

#[test]
fn driver_auth_failure_clears_only_after_passing_credential_check() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit {
        claude: 50,
        codex: 50,
        grok: 0,
        kiro: 0,
        agy: 0,
        agy_3p: 0,
    })
    .unwrap();

    let t0 = 10_000;
    db.record_driver_auth_failure(
        &boss_engine_driver::DriverAuthFailure::new("claude", "OAuth token has expired"),
        t0,
    )
    .unwrap();

    // Inconclusive check does NOT clear; preserves failed_since and updates last_checked.
    let cleared = db
        .clear_driver_auth_failure_after_check(
            "claude",
            &boss_engine_driver::DriverAuthCheckOutcome::Inconclusive("network timeout".to_owned()),
            t0 + 60,
        )
        .unwrap();
    assert!(!cleared);
    let stored = &db.list_driver_auth_failures().unwrap()["claude"];
    assert_eq!(stored.failed_since_epoch_s, t0);
    assert_eq!(stored.last_checked_epoch_s, t0 + 60);

    // Unauthenticated check does NOT clear; preserves failed_since and updates reason + last_checked.
    let cleared = db
        .clear_driver_auth_failure_after_check(
            "claude",
            &boss_engine_driver::DriverAuthCheckOutcome::Unauthenticated(boss_engine_driver::DriverAuthFailure::new(
                "claude",
                "still not logged in",
            )),
            t0 + 120,
        )
        .unwrap();
    assert!(!cleared);
    let stored = &db.list_driver_auth_failures().unwrap()["claude"];
    assert_eq!(stored.failed_since_epoch_s, t0);
    assert_eq!(stored.last_checked_epoch_s, t0 + 120);
    assert!(stored.reason.contains("still not logged in"), "{}", stored.reason);

    // Authenticated check explicitly clears the auth failure and restores routing.
    let cleared = db
        .clear_driver_auth_failure_after_check(
            "claude",
            &boss_engine_driver::DriverAuthCheckOutcome::Authenticated,
            t0 + 180,
        )
        .unwrap();
    assert!(cleared);
    assert!(db.list_driver_auth_failures().unwrap().is_empty());

    let availability = db.driver_availability().unwrap();
    assert!(!availability.all_unavailable);
    assert_eq!(
        availability.effective,
        Some(boss_protocol::DriverTrafficSplit {
            claude: 50,
            codex: 50,
            grok: 0,
            kiro: 0,
            agy: 0,
            agy_3p: 0,
        })
    );
    let conn = db.connect().unwrap();
    let general = available_drivers(&conn, &["claude", "codex"], None).unwrap();
    assert_eq!(general.available, vec!["claude", "codex"]);
    let review = available_drivers_for_review_pool(&conn, &["claude", "codex"], None).unwrap();
    assert_eq!(review.available, vec!["claude", "codex"]);
    drop(conn);

    // Unauthenticated check on a driver with NO active auth failure must NOT create a new entry.
    let cleared = db
        .clear_driver_auth_failure_after_check(
            "codex",
            &boss_engine_driver::DriverAuthCheckOutcome::Unauthenticated(boss_engine_driver::DriverAuthFailure::new(
                "codex",
                "probe failed",
            )),
            t0 + 240,
        )
        .unwrap();
    assert!(!cleared);
    assert!(
        !db.list_driver_auth_failures().unwrap().contains_key("codex"),
        "clear_driver_auth_failure_after_check must not create new entries for healthy drivers"
    );
}

#[test]
fn agy_routes_share_auth_failure_and_clear_from_either_route() {
    let (_dir, db) = open_db();
    for (failed, checked) in [("agy", "agy-3p"), ("agy-3p", "agy")] {
        db.record_driver_auth_failure(
            &boss_engine_driver::DriverAuthFailure::new(failed, "Please sign in to view available models"),
            10_000,
        )
        .unwrap();
        let failures = db.list_driver_auth_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert!(failures.contains_key("agy"));
        let availability = db.driver_availability().unwrap();
        for slug in ["agy", "agy-3p"] {
            assert!(
                availability
                    .exclusions
                    .iter()
                    .any(|reason| reason.starts_with(&format!("{slug} excluded: authentication failed")))
            );
        }
        let conn = db.connect().unwrap();
        for select in [available_drivers, available_drivers_for_review_pool] {
            let selection = select(&conn, &["agy", "agy-3p", "codex"], None).unwrap();
            assert_eq!(selection.available, vec!["codex"]);
            assert_eq!(selection.exhausted, vec!["agy", "agy-3p"]);
        }
        drop(conn);
        assert!(
            db.clear_driver_auth_failure_after_check(
                checked,
                &boss_engine_driver::DriverAuthCheckOutcome::Authenticated,
                10_060,
            )
            .unwrap()
        );
        assert!(db.list_driver_auth_failures().unwrap().is_empty());
    }
}

#[test]
fn legacy_agy_auth_entries_merge_under_one_credential() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let legacy = serde_json::json!({
        "agy": {"driver":"agy", "failed_since_epoch_s":100, "last_checked_epoch_s":150, "reason":"old"},
        "agy-3p": {"driver":"agy-3p", "failed_since_epoch_s":120, "last_checked_epoch_s":200, "reason":"new"}
    });
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES ('driver_auth_failures',?1)",
        [legacy.to_string()],
    )
    .unwrap();
    drop(conn);
    let entries = db.list_driver_auth_failures().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries["agy"].failed_since_epoch_s, 100);
    assert_eq!(entries["agy"].last_checked_epoch_s, 200);
    assert_eq!(entries["agy"].reason, "new");
    assert!(
        db.clear_driver_auth_failure_after_check(
            "agy-3p",
            &boss_engine_driver::DriverAuthCheckOutcome::Authenticated,
            250,
        )
        .unwrap()
    );
    assert!(db.list_driver_auth_failures().unwrap().is_empty());
}

#[test]
fn auth_wait_reason_is_stored_without_reset_and_audit_explains_exclusion() {
    for mixed in [false, true] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
            .unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "authentication hold");
        let exec = create_ready_chore_execution(&db, &task.id);
        let failure = boss_engine_driver::DriverAuthFailure::new("agy", "Not logged in");
        db.record_driver_auth_failure(&failure, now()).unwrap();
        // A stale quota record must never conceal the sign-in requirement.
        record_exhaustion(&db.connect().unwrap(), "agy", "old", &quota(Some(now() + 7200)), now()).unwrap();
        if mixed {
            record_exhaustion(
                &db.connect().unwrap(),
                "claude",
                "old",
                &quota(Some(now() + 3600)),
                now(),
            )
            .unwrap();
        } else {
            db.record_driver_auth_failure(
                &boss_engine_driver::DriverAuthFailure::new("claude", "Signed out"),
                now(),
            )
            .unwrap();
        }
        let err = db.refresh_execution_driver_decision(&exec.id).unwrap_err();
        let wait = err.downcast_ref::<DriverAllocationWait>().unwrap();
        let stored = db.get_execution(&exec.id).unwrap().dispatch_wait_reason.unwrap();
        assert_eq!(stored, wait.to_string());
        assert!(
            stored.contains("agy: authentication failed, sign in required: Not logged in"),
            "{stored}"
        );
        assert!(!stored.contains("agy quota"), "{stored}");
        if mixed {
            assert!(stored.contains("Waiting for claude quota reset at "), "{stored}");
        } else {
            assert!(!stored.contains("reset"), "{stored}");
            assert!(!stored.contains("until"), "{stored}");
        }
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
            exclusions
                .iter()
                .any(|value| value.as_str() == Some("agy: authentication failed, sign in required: Not logged in")),
            "{snapshot}"
        );
        assert!(
            !exclusions
                .iter()
                .any(|value| value.as_str().is_some_and(|s| s.starts_with("agy: quota"))),
            "{snapshot}"
        );
    }
}

#[test]
fn review_batch_auth_wait_reason_overrides_stale_quota_and_preserves_other_refusals() {
    for mixed in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore_manual(&db, &product.id, "review authentication hold");
        db.connect().unwrap().execute(
            "UPDATE tasks SET status='in_review', pr_url='https://github.com/example/repo/pull/42', pr_head_sha='head-sha' WHERE id=?1",
            [&task.id]).unwrap();
        let ReviewBatchDispatch::Created { batch, .. } = db
            .create_pre_merge_review_batch_for_pool(review_batch_input(&task.id), "https://github.com/example/repo", 4)
            .unwrap()
        else {
            panic!("expected batch admission");
        };
        db.record_driver_auth_failure(
            &boss_engine_driver::DriverAuthFailure::new("claude", "Not logged in"),
            now(),
        )
        .unwrap();
        record_exhaustion(
            &db.connect().unwrap(),
            "claude",
            "old",
            &quota(Some(now() + 7200)),
            now(),
        )
        .unwrap();
        if mixed {
            record_exhaustion(
                &db.connect().unwrap(),
                "codex",
                "old",
                &quota(Some(now() + 3600)),
                now(),
            )
            .unwrap();
        } else {
            db.record_driver_auth_failure(
                &boss_engine_driver::DriverAuthFailure::new("codex", "Signed out"),
                now(),
            )
            .unwrap();
        }
        db.reconcile_review_batches_for_quota_for_pool(4).unwrap();
        let parked = db.review_batch(&batch.id).unwrap().unwrap();
        let reason = parked.quota_parked_reason.unwrap();
        assert!(
            reason.contains("claude: authentication failed, sign in required: Not logged in"),
            "{reason}"
        );
        assert!(!reason.contains("claude: 429"), "{reason}");
        assert!(!reason.contains("unavailable until"), "{reason}");
        // Review-batch park text always includes a recheck timestamp; that is
        // not an auth-hold expiry. Auth-only drivers still must not look like
        // quota exhaustion.
        assert!(reason.contains("quota reset or retry at "), "{reason}");
        if mixed {
            assert!(reason.contains("codex: 429: quota exhausted"), "{reason}");
        } else {
            assert!(
                reason.contains("codex: authentication failed, sign in required: Signed out"),
                "{reason}"
            );
            assert!(!reason.contains("codex: 429"), "{reason}");
        }
        let members = db.review_batch_members(&batch.id).unwrap();
        let claude = members
            .iter()
            .find(|member| member.requested_driver == "claude")
            .unwrap();
        let exec = db.get_execution(claude.execution_id.as_deref().unwrap()).unwrap();
        assert_eq!(exec.dispatch_wait_reason.as_deref(), Some(reason.as_str()));
    }
}
