use super::*;
use boss_protocol::{
    DriverCreditState, DriverQuotaEntry, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaSnapshot,
    DriverQuotaWindow,
};

fn snapshot(now: i64, credits: Option<DriverCreditState>) -> DriverQuotaSnapshot {
    DriverQuotaSnapshot {
        entries: ["agy", "agy-3p"]
            .into_iter()
            .map(|driver| {
                let mut reading = DriverQuotaReading::from_windows(
                    vec![
                        DriverQuotaLimit::builder()
                            .id("weekly")
                            .label("Weekly")
                            .applies_to_dispatch(true)
                            .used_percent(100.0)
                            .window(DriverQuotaWindow::Weekly)
                            .resets_at_epoch_s(now + 271020)
                            .source("agy --print /usage")
                            .build(),
                        DriverQuotaLimit::builder()
                            .id("5h")
                            .label("Five hour")
                            .applies_to_dispatch(true)
                            .used_percent(100.0)
                            .window(DriverQuotaWindow::from_minutes(300))
                            .resets_at_epoch_s(now + 10080)
                            .source("agy --print /usage")
                            .build(),
                    ],
                    0,
                );
                reading.credits = credits;
                DriverQuotaEntry {
                    driver: driver.into(),
                    observed_at_epoch_s: now,
                    outcome: DriverQuotaOutcome::Reading(reading),
                }
            })
            .collect(),
        ..Default::default()
    }
}
fn credits(enabled: Option<bool>, balance: Option<u64>) -> Option<DriverCreditState> {
    Some(DriverCreditState {
        codex: None,
        enabled,
        remaining_credits: balance,
        claude: None,
    })
}
fn assert_available(db: &WorkDb, expected: bool) {
    let conn = db.connect().unwrap();
    for driver in ["agy", "agy-3p"] {
        assert_eq!(
            crate::driver_exhaustion::available_drivers_with_model(&conn, &[driver], None, None).is_ok(),
            expected,
            "{driver}"
        );
        assert_eq!(
            crate::driver_exhaustion::driver_availability(&conn)
                .unwrap()
                .blocked
                .iter()
                .any(|block| block.driver == driver),
            !expected
        );
    }
}

#[test]
fn positive_enabled_credits_release_quota_and_pacing_but_all_unknown_states_hold() {
    for (credit_state, expected) in [
        (credits(Some(true), Some(20000)), true),
        (credits(Some(true), Some(0)), false),
        (credits(Some(false), Some(20000)), false),
        (credits(None, Some(20000)), false),
        (credits(Some(true), None), false),
        (None, false),
    ] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now, credit_state), now).unwrap();
        assert_available(&db, expected);
    }
}

#[test]
fn runtime_switch_restores_stored_quota_without_another_probe() {
    let (_dir, db) = crate::test_support::open_db();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    db.record_quota_snapshot(&snapshot(now, credits(Some(true), Some(20000))), now)
        .unwrap();
    assert_available(&db, true);
    db.set_agy_credit_aware(false).unwrap();
    assert_available(&db, false);
    db.set_agy_credit_aware(true).unwrap();
    assert_available(&db, true);
}

#[test]
fn new_credits_release_old_refusal_but_runtime_429_on_credits_survives_refresh() {
    let (_dir, db) = crate::test_support::open_db();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let signal = crate::driver_exhaustion_tests::quota(Some(now + 271020));
    for driver in ["agy", "agy-3p"] {
        db.record_driver_exhaustion(driver, "old-run", &signal, now - 3)
            .unwrap();
    }
    assert_available(&db, false);
    db.record_quota_snapshot(&snapshot(now - 2, credits(Some(true), Some(20000))), now)
        .unwrap();
    assert_available(&db, true);
    for driver in ["agy", "agy-3p"] {
        db.record_driver_exhaustion(driver, "credit-run", &signal, now - 1)
            .unwrap();
    }
    assert_available(&db, false);
    db.record_quota_snapshot(&snapshot(now, credits(Some(true), Some(19999))), now)
        .unwrap();
    assert_available(&db, false);
}

#[test]
fn credit_read_failures_and_expired_observations_restore_quota_holds() {
    for unavailable in [false, true] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now - 2, credits(Some(true), Some(20000))), now)
            .unwrap();
        assert_available(&db, true);
        let mut failed = snapshot(now, None);
        if unavailable {
            for entry in &mut failed.entries {
                entry.outcome = DriverQuotaOutcome::Unavailable {
                    kind: boss_protocol::DriverQuotaFailureKind::Unparseable,
                    reason: "unreadable".into(),
                };
            }
        }
        db.record_quota_snapshot(&failed, now).unwrap();
        assert_available(&db, false);
    }
    let (_dir, db) = crate::test_support::open_db();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old = now - AGY_CREDIT_FRESHNESS_SECS - 1;
    db.record_quota_snapshot(&snapshot(old, credits(Some(true), Some(20000))), old)
        .unwrap();
    assert_available(&db, false);
}

#[test]
fn runtime_refusal_stays_authoritative_after_credit_observation_expires_or_flag_changes() {
    for flag_off in [false, true] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let observed = if flag_off {
            now - 1
        } else {
            now - AGY_CREDIT_FRESHNESS_SECS - 1
        };
        db.record_quota_snapshot(&snapshot(observed, credits(Some(true), Some(20000))), observed)
            .unwrap();
        if flag_off {
            db.set_agy_credit_aware(false).unwrap();
        }
        let signal = crate::driver_exhaustion_tests::quota(Some(now + 271020));
        for driver in ["agy", "agy-3p"] {
            db.record_driver_exhaustion(driver, "long-running-credit-worker", &signal, now)
                .unwrap();
        }
        db.set_agy_credit_aware(true).unwrap();
        db.record_quota_snapshot(&snapshot(now, credits(Some(true), Some(19999))), now)
            .unwrap();
        assert_available(&db, false);
    }
}

#[test]
fn credits_promptly_release_parked_items_without_waiting_for_weekly_reset() {
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
    for driver in ["agy", "agy-3p"] {
        let (_dir, db) = open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "credit recovery");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver=?2 WHERE id=?1", params![task.id, driver])
            .unwrap();
        let execution = create_ready_chore_execution(&db, &task.id);
        db.record_quota_snapshot(&snapshot(now - 1, credits(Some(true), Some(0))), now)
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        assert!(
            db.get_execution(&execution.id)
                .unwrap()
                .dispatch_not_before
                .unwrap()
                .parse::<i64>()
                .unwrap()
                > now + 86400
        );
        db.record_quota_snapshot(&snapshot(now, credits(Some(true), Some(20000))), now)
            .unwrap();
        assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_not_before, None);
        assert!(
            db.list_ready_executions()
                .unwrap()
                .iter()
                .any(|ready| ready.id == execution.id)
        );
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.check_provider_before_launch(&execution.id, driver).unwrap();
    }
}

#[test]
fn credits_readmit_review_member_parked_by_old_429_but_not_new_credit_refusal() {
    use crate::test_support::{create_test_chore_manual, create_test_product, open_db};
    let (_dir, db) = open_db();
    // Exercise assigned-driver holds through the legacy-policy kill switch.
    db.set_metadata("review_current_pair_fallback", "false").unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, &product.id, "review credit recovery");
    let signal = crate::driver_exhaustion_tests::quota(Some(now + 271020));
    db.record_driver_exhaustion("claude", "prior-claude-run", &signal, now - 2)
        .unwrap();
    let mut input = crate::driver_exhaustion_tests::review_batch_input(&task.id);
    input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } =
        db.create_pre_merge_review_batch(input, "example/repo").unwrap()
    else {
        panic!("expected solo review batch");
    };
    let execution = &executions[0];
    assert_eq!(db.review_batch_members(&batch.id).unwrap()[0].requested_driver, "agy");
    let refusal = boss_engine_driver::HardDriverRefusal {
        reason: "ResourceExhausted, HTTP 429: Individual quota reached. Resets in 103h10m7s".into(),
        reset_epoch_s: Some(now + 371407),
    };
    db.record_review_driver_refusal_and_park(&execution.id, "agy", &refusal, now - 1)
        .unwrap();
    assert!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until.unwrap() > now + 86400);
    assert!(
        !db.list_ready_executions()
            .unwrap()
            .iter()
            .any(|ready| ready.id == execution.id)
    );
    db.record_quota_snapshot(&snapshot(now, credits(Some(true), Some(20000))), now)
        .unwrap();
    assert_eq!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until, None);
    assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_not_before, None);
    assert!(
        db.list_ready_executions()
            .unwrap()
            .iter()
            .any(|ready| ready.id == execution.id)
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.check_provider_before_launch(&execution.id, "agy").unwrap();
    db.record_review_driver_refusal_and_park(&execution.id, "agy", &refusal, now)
        .unwrap();
    assert!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until.unwrap() > now + 86400);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
}

#[derive(Clone)]
struct LogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn unreadable_credit_state_warns_and_holds() {
    let (_dir, db) = crate::test_support::open_db();
    let output = LogWriter(Default::default());
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now, credits(Some(true), None)), now)
            .unwrap();
        assert_available(&db, false);
    });
    let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("WARN") && log.contains("agy credit state unknown"),
        "{log}"
    );
}

#[test]
fn launch_credit_context_survives_failed_and_flag_off_quota_only_refreshes() {
    for flag_off in [false, true] {
        for hard_refusal in [false, true] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            db.record_quota_snapshot(&snapshot(now - 3, credits(Some(true), Some(20000))), now)
                .unwrap();
            for driver in ["agy", "agy-3p"] {
                db.check_provider_before_launch("credit-worker", driver).unwrap();
            }
            let mut failed = snapshot(now - 2, None);
            if flag_off {
                db.set_agy_credit_aware(false).unwrap();
            } else {
                for entry in &mut failed.entries {
                    entry.outcome = DriverQuotaOutcome::Unavailable {
                        kind: boss_protocol::DriverQuotaFailureKind::Unparseable,
                        reason: "failed read".into(),
                    };
                }
            }
            db.record_quota_snapshot(&failed, now).unwrap();
            assert_available(&db, false);
            for driver in ["agy", "agy-3p"] {
                if hard_refusal {
                    crate::driver_exhaustion::record_hard_driver_refusal_in(
                        &db.connect().unwrap(),
                        driver,
                        "credit-worker",
                        &boss_engine_driver::HardDriverRefusal {
                            reason: "HTTP 429 quota exhausted".into(),
                            reset_epoch_s: Some(now + 3600),
                        },
                        now - 1,
                    )
                    .unwrap();
                } else {
                    db.record_driver_exhaustion(
                        driver,
                        "credit-worker",
                        &crate::driver_exhaustion_tests::quota(Some(now + 3600)),
                        now - 1,
                    )
                    .unwrap();
                }
            }
            db.set_agy_credit_aware(true).unwrap();
            db.record_quota_snapshot(&snapshot(now, credits(Some(true), Some(19999))), now)
                .unwrap();
            assert_available(&db, false);
        }
    }
}

#[test]
fn credit_samples_remain_usable_between_two_background_intervals() {
    let (_dir, db) = crate::test_support::open_db();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let cadence = DRIVER_QUOTA_SAMPLE_INTERVAL.as_secs() as i64;
    for observed in [now - cadence, now] {
        db.record_quota_snapshot(&snapshot(observed, credits(Some(true), Some(20000))), observed)
            .unwrap();
        let conn = db.connect().unwrap();
        for age in [cadence, cadence + 60] {
            assert_eq!(available(&conn, observed + age).unwrap().get("agy"), Some(&true));
        }
    }
}

#[test]
fn disabled_credit_policy_does_not_warn_for_quota_only_samples() {
    let (_dir, db) = crate::test_support::open_db();
    db.set_agy_credit_aware(false).unwrap();
    let output = LogWriter(Default::default());
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now, None), now).unwrap();
    });
    let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("agy credit state unknown"), "{log}");
}
