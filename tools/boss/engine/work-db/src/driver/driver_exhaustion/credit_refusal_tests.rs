use super::*;
use boss_engine_driver::{HardDriverRefusal, ProviderLimitKind, ProviderLimitSignal};
use boss_protocol::{DriverQuotaFailureKind, DriverQuotaSnapshot, DriverQuotaWindow};

fn weekly_snapshot(driver: &str, now: i64, payable: bool) -> DriverQuotaSnapshot {
    let mut snapshot = if driver == "claude" {
        super::tests::snapshot(
            now,
            Some(payable),
            Some(if payable { 215433 } else { 0 }),
            Some(payable),
        )
    } else {
        super::tests::codex_snapshot(now, Some(payable))
    };
    let DriverQuotaOutcome::Reading(reading) = &mut snapshot.entries[0].outcome else {
        unreachable!()
    };
    reading.windows[0].window = DriverQuotaWindow::Weekly;
    reading.windows[0].resets_at_epoch_s = Some(now + 4 * 86400);
    snapshot
}

fn weekly_refusal(now: i64) -> ProviderLimitSignal {
    ProviderLimitSignal {
        kind: ProviderLimitKind::QuotaExhausted,
        provider_message: "You've hit your weekly limit · resets Dec 22 at 6pm (America/Chicago)".into(),
        reset_epoch_s: Some(now + 4 * 86400),
        retry_after_secs: None,
    }
}

fn assert_held(db: &WorkDb, driver: &str, held: bool) {
    let conn = db.connect().unwrap();
    assert_eq!(super::super::available_drivers(&conn, &[driver], None).is_err(), held);
    assert_eq!(
        super::super::available_drivers_for_review_pool(&conn, &[driver], None).is_err(),
        held
    );
    drop(conn);
    assert_eq!(
        db.driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|b| b.driver == driver),
        held
    );
}

#[test]
fn weekly_refusal_lifts_on_next_credit_observation_and_flag_rollback_restores_it() {
    for driver in ["claude", "codex"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now - 3)
            .unwrap();
        assert_held(&db, driver, true);
        db.record_quota_snapshot(&weekly_snapshot(driver, now - 2, false), now)
            .unwrap();
        assert_held(&db, driver, true);
        db.record_quota_snapshot(&weekly_snapshot(driver, now - 1, true), now)
            .unwrap();
        assert_held(&db, driver, false);
        assert!(db.list_driver_exhaustion().unwrap().contains_key(driver));
        db.set_usage_credit_refusal_recovery(false).unwrap();
        assert_held(&db, driver, true);
        db.set_usage_credit_refusal_recovery(true).unwrap();
        assert_held(&db, driver, false);
    }
}

#[test]
fn weekly_refusal_needs_enabled_payable_credits_with_headroom() {
    for (enabled, remaining, payable) in [
        (Some(false), Some(215433), Some(true)),
        (Some(true), Some(0), Some(true)),
        (Some(true), Some(215433), Some(false)),
        (Some(true), Some(215433), None),
    ] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_driver_exhaustion("claude", "subscription-run", &weekly_refusal(now), now - 1)
            .unwrap();
        db.record_quota_snapshot(&super::tests::snapshot(now, enabled, remaining, payable), now)
            .unwrap();
        assert_held(&db, "claude", true);
    }
}

#[test]
fn refusal_on_credits_survives_failed_observations_and_runtime_rollback() {
    for driver in ["claude", "codex"] {
        for hard in [false, true] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now - 4)
                .unwrap();
            db.record_quota_snapshot(&weekly_snapshot(driver, now - 3, true), now)
                .unwrap();
            db.check_provider_before_launch("credit-run", driver).unwrap();
            let mut failed = weekly_snapshot(driver, now - 2, false);
            failed.entries[0].outcome = DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: "probe timed out".into(),
            };
            db.record_quota_snapshot(&failed, now).unwrap();
            db.set_usage_credit_refusal_recovery(false).unwrap();
            if hard {
                super::super::record_hard_driver_refusal_in(
                    &db.connect().unwrap(),
                    driver,
                    "credit-run",
                    &HardDriverRefusal {
                        reason: "HTTP 429 quota exhausted".into(),
                        reset_epoch_s: Some(now + 3600),
                    },
                    now - 1,
                )
                .unwrap();
            } else {
                db.record_driver_exhaustion(driver, "credit-run", &weekly_refusal(now), now - 1)
                    .unwrap();
            }
            db.set_usage_credit_refusal_recovery(true).unwrap();
            db.record_quota_snapshot(&weekly_snapshot(driver, now, true), now)
                .unwrap();
            assert_held(&db, driver, true);
        }
    }
}

#[test]
fn billing_and_auth_refusals_are_not_subscription_capacity() {
    for driver in ["claude", "codex"] {
        for message in [
            "credit balance is too low",
            "credits_depleted",
            "credits depleted",
            "workspace_owner_usage_limit_reached",
            "HTTP 402 payment required",
            "authentication_error",
        ] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            super::super::record_hard_driver_refusal_in(
                &db.connect().unwrap(),
                driver,
                "old-run",
                &HardDriverRefusal {
                    reason: message.into(),
                    reset_epoch_s: None,
                },
                now - 1,
            )
            .unwrap();
            db.record_quota_snapshot(&weekly_snapshot(driver, now, true), now)
                .unwrap();
            assert_held(&db, driver, true);
        }
    }
}

#[test]
fn next_credit_observation_releases_parked_work_and_a_real_refusal_holds_again() {
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product};
    for driver in ["claude", "codex"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "weekly credit recovery");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver=?2 WHERE id=?1", params![task.id, driver])
            .unwrap();
        let execution = create_ready_chore_execution(&db, &task.id);
        db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now - 2)
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        assert!(db.get_execution(&execution.id).unwrap().dispatch_not_before.is_some());
        db.record_quota_snapshot(&weekly_snapshot(driver, now - 1, true), now)
            .unwrap();
        assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_not_before, None);
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.check_provider_before_launch(&execution.id, driver).unwrap();
        db.record_driver_exhaustion(driver, &execution.id, &weekly_refusal(now), now)
            .unwrap();
        assert_held(&db, driver, true);
    }
}

#[test]
fn credits_readmit_parked_review_batches_and_new_refusals_park_them_again() {
    use crate::test_support::{create_test_chore_manual, create_test_product};
    let (_dir, db) = crate::test_support::open_db();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, &product.id, "review weekly credit recovery");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(
            crate::driver_exhaustion_tests::review_batch_input(&task.id),
            "example/repo",
        )
        .unwrap()
    else {
        panic!("expected review batch");
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    // A batch parks only when none of its reviewers can progress.
    for member in members.iter().filter(|member| member.requested_driver != "claude") {
        db.record_driver_exhaustion(
            &member.requested_driver,
            "other-reviewer",
            &weekly_refusal(now),
            now - 3,
        )
        .unwrap();
    }
    let member = members.iter().find(|m| m.requested_driver == "claude").unwrap();
    let execution = member.execution_id.as_deref().unwrap();
    let refusal = HardDriverRefusal {
        reason: weekly_refusal(now).provider_message,
        reset_epoch_s: Some(now + 4 * 86400),
    };
    db.record_review_driver_refusal_and_park(execution, "claude", &refusal, now - 2)
        .unwrap();
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_until
            .is_some()
    );
    db.record_quota_snapshot(&weekly_snapshot("claude", now - 1, true), now)
        .unwrap();
    assert_eq!(db.review_batch(&batch.id).unwrap().unwrap().quota_parked_until, None);
    assert_eq!(db.get_execution(execution).unwrap().dispatch_not_before, None);
    assert!(
        db.list_ready_executions()
            .unwrap()
            .iter()
            .any(|ready| ready.id == execution)
    );
    db.check_provider_before_launch(execution, "claude").unwrap();
    db.record_review_driver_refusal_and_park(execution, "claude", &refusal, now)
        .unwrap();
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_until
            .is_some()
    );
    assert_eq!(
        db.claim_execution_for_dispatch(execution).unwrap(),
        DispatchClaimOutcome::Rejected
    );
}

#[test]
fn refusal_after_credits_become_available_mid_run_still_holds() {
    for driver in ["claude", "codex", "agy", "agy-3p"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.check_provider_before_launch("subscription-run", driver).unwrap();
        let mut snapshot = weekly_snapshot("claude", now - 1, true);
        if driver == "codex" {
            snapshot = weekly_snapshot(driver, now - 1, true);
        } else if crate::agy_credits::is_agy(driver) {
            snapshot.entries[0].driver = driver.into();
            let DriverQuotaOutcome::Reading(reading) = &mut snapshot.entries[0].outcome else {
                unreachable!()
            };
            reading.credits = Some(DriverCreditState {
                enabled: Some(true),
                remaining_credits: Some(20000),
                claude: None,
                codex: None,
            });
        }
        db.record_quota_snapshot(&snapshot, now).unwrap();
        assert_held(&db, driver, false);
        db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now)
            .unwrap();
        assert_held(&db, driver, true);
    }
}

#[test]
fn usage_credit_refusal_evidence_survives_recovery_disabled_mid_run() {
    for driver in ["claude", "codex"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.check_provider_before_launch("subscription-run", driver).unwrap();
        db.set_usage_credit_refusal_recovery(false).unwrap();
        db.record_quota_snapshot(&weekly_snapshot(driver, now - 1, true), now)
            .unwrap();
        db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now)
            .unwrap();
        assert_held(&db, driver, true);
        db.set_usage_credit_refusal_recovery(true).unwrap();
        assert_held(&db, driver, true);
    }
}

fn credit_snapshot(driver: &str, now: i64) -> DriverQuotaSnapshot {
    let mut snapshot = weekly_snapshot(
        if crate::agy_credits::is_agy(driver) {
            "claude"
        } else {
            driver
        },
        now,
        true,
    );
    if crate::agy_credits::is_agy(driver) {
        snapshot.entries[0].driver = driver.into();
        let DriverQuotaOutcome::Reading(reading) = &mut snapshot.entries[0].outcome else {
            unreachable!()
        };
        reading.credits = Some(DriverCreditState {
            enabled: Some(true),
            remaining_credits: Some(20000),
            claude: None,
            codex: None,
        });
    }
    snapshot
}

fn set_credit_aware(db: &WorkDb, driver: &str, enabled: bool) {
    match driver {
        "claude" => db.set_claude_credit_aware(enabled),
        "codex" => db.set_codex_credit_aware(enabled),
        _ => db.set_agy_credit_aware(enabled),
    }
    .unwrap();
}

#[test]
fn expired_or_disabled_prelaunch_credits_do_not_stamp_credit_refusals() {
    for driver in ["claude", "codex", "agy", "agy-3p"] {
        for disabled in [false, true] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            let observed = if disabled { now } else { now - 86400 };
            if disabled {
                set_credit_aware(&db, driver, false);
            }
            let sample = credit_snapshot(driver, observed);
            let conn = db.connect().unwrap();
            if crate::agy_credits::is_agy(driver) {
                crate::agy_credits::record(&conn, &sample.entries[0], now).unwrap();
            } else {
                super::record(&conn, &sample.entries[0], now).unwrap();
            }
            drop(conn);
            // Exercise the exact stored launch context without requiring plan
            // capacity from the deliberately exhausted subscription fixture.
            super::super::credit_refusals::remember_execution(&db.connect().unwrap(), "subscription-run", driver, now)
                .unwrap();
            db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now)
                .unwrap();
            assert_held(&db, driver, true);
            if disabled {
                set_credit_aware(&db, driver, true);
            }
            db.record_quota_snapshot(&credit_snapshot(driver, now), now).unwrap();
            assert_held(&db, driver, false);
        }
    }
}

#[test]
fn mid_run_credit_evidence_survives_failed_probe_before_refusal() {
    for driver in ["claude", "codex"] {
        for hard in [false, true] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            db.check_provider_before_launch("subscription-run", driver).unwrap();
            db.record_quota_snapshot(&weekly_snapshot(driver, now - 3, true), now)
                .unwrap();
            let mut failed = weekly_snapshot(driver, now - 2, false);
            failed.entries[0].outcome = DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: "probe timed out".into(),
            };
            db.record_quota_snapshot(&failed, now).unwrap();
            if hard {
                super::super::record_hard_driver_refusal_in(
                    &db.connect().unwrap(),
                    driver,
                    "subscription-run",
                    &HardDriverRefusal {
                        reason: weekly_refusal(now).provider_message,
                        reset_epoch_s: Some(now + 86400),
                    },
                    now,
                )
                .unwrap();
            } else {
                db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now)
                    .unwrap();
            }
            db.record_quota_snapshot(&weekly_snapshot(driver, now - 1, true), now)
                .unwrap();
            assert_held(&db, driver, true);
        }
    }
}

#[test]
fn credit_covered_probe_reservations_preserve_expired_raw_refusal() {
    for driver in ["claude", "codex"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut refusal = weekly_refusal(now);
        refusal.reset_epoch_s = None;
        db.record_driver_exhaustion(driver, "subscription-run", &refusal, now - 86400)
            .unwrap();
        let mut credit_only = weekly_snapshot(driver, now, true);
        let DriverQuotaOutcome::Reading(reading) = &mut credit_only.entries[0].outcome else {
            unreachable!()
        };
        reading.windows.clear();
        db.record_quota_snapshot(&credit_only, now).unwrap();
        assert_eq!(
            db.list_driver_exhaustion().unwrap()[driver].refusal_reset_reported,
            Some(false)
        );
        let before = serde_json::to_value(db.list_driver_exhaustion().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        assert!(!super::super::reserve_probe(&conn, "credit-run", driver).unwrap());
        assert!(!super::super::reserve_review_probe(&conn, "credit-review", driver).unwrap());
        drop(conn);
        db.check_provider_before_launch("credit-run", driver).unwrap();
        assert_eq!(
            serde_json::to_value(db.list_driver_exhaustion().unwrap()).unwrap(),
            before
        );
        db.set_usage_credit_refusal_recovery(false).unwrap();
        // An expired refusal with no reported reset admits one serialized
        // probe on rollback; the preserved raw refusal must reserve it again.
        assert!(super::super::reserve_probe(&db.connect().unwrap(), "rollback-probe", driver).unwrap());
        assert_eq!(
            db.list_driver_exhaustion().unwrap()[driver]
                .refusal_probe_execution_id
                .as_deref(),
            Some("rollback-probe")
        );
    }
}

#[test]
fn disabled_mid_run_samples_are_not_credit_evidence() {
    for driver in ["claude", "codex", "agy", "agy-3p"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.check_provider_before_launch("subscription-run", driver).unwrap();
        set_credit_aware(&db, driver, false);
        db.record_quota_snapshot(&credit_snapshot(driver, now), now).unwrap();
        db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now)
            .unwrap();
        set_credit_aware(&db, driver, true);
        db.record_quota_snapshot(&credit_snapshot(driver, now), now).unwrap();
        assert_held(&db, driver, false);
    }
}

#[test]
fn agy_spawn_without_credit_preference_stays_subscription_only_after_reenable() {
    for driver in ["agy", "agy-3p"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.set_agy_credit_aware(false).unwrap();
        db.check_provider_before_launch("subscription-run", driver).unwrap();
        db.set_agy_credit_aware(true).unwrap();
        db.record_quota_snapshot(&credit_snapshot(driver, now), now).unwrap();
        db.record_driver_exhaustion(driver, "subscription-run", &weekly_refusal(now), now)
            .unwrap();
        assert_held(&db, driver, false);
    }
}

#[test]
fn older_negative_launch_context_does_not_inherit_current_credit_sample() {
    for driver in ["claude", "codex"] {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&weekly_snapshot(driver, now, true), now)
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO metadata(key,value) VALUES (?1,'false')",
                [format!("usage_execution_credits:older-run:{driver}")],
            )
            .unwrap();
        db.record_driver_exhaustion(driver, "older-run", &weekly_refusal(now), now)
            .unwrap();
        assert_held(&db, driver, false);
    }
}
