use crate::driver_exhaustion_tests::{now, quota, quota_snapshot};
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::*;

#[test]
fn display_only_exhaustion_never_creates_a_hold() {
    let (_dir, db) = open_db();
    assert!(
        !db.record_quota_snapshot(&quota_snapshot(now(), &[(100.0, None, false)]), now())
            .unwrap()
    );
    assert!(db.list_driver_exhaustion().unwrap().is_empty());
}

#[test]
fn kiro_plan_only_reading_neither_creates_nor_clears_a_provider_hold() {
    let (_dir, db) = open_db();
    let observed = now();
    for held in [false, true] {
        if held {
            db.record_driver_exhaustion("kiro", "provider refused", &quota(Some(observed + 3600)), observed)
                .unwrap();
        }
        let before = db.list_driver_exhaustion().unwrap();
        for (index, percent) in [100.0, 0.0].into_iter().enumerate() {
            let sampled = observed + 1 + index as i64 + i64::from(held) * 2;
            let mut snapshot = quota_snapshot(sampled, &[(percent, None, true)]);
            snapshot.entries[0].driver = "kiro".into();
            let boss_protocol::DriverQuotaOutcome::Reading(reading) = &mut snapshot.entries[0].outcome else {
                panic!("reading")
            };
            reading.display_only_reason = Some("Plan credits omit additive pools".into());
            assert!(!db.record_quota_snapshot(&snapshot, sampled).unwrap());
            assert_eq!(db.list_driver_exhaustion().unwrap(), before);
        }
    }
}

#[test]
fn expired_failure_is_replaced_with_fresh_quota_diagnostics() {
    let (_dir, db) = open_db();
    let observed = now();
    db.record_driver_exhaustion("agy", "failed", &quota(Some(observed - 1)), observed - 1000)
        .unwrap();
    db.record_quota_snapshot(
        &quota_snapshot(observed, &[(100.0, Some(observed + 7200), true)]),
        observed,
    )
    .unwrap();
    let row = &db.list_driver_exhaustion().unwrap()["agy"];
    assert_eq!(row.source, crate::driver_exhaustion::DriverExhaustionSource::QuotaRead);
    assert_eq!(row.window_label.as_deref(), Some("Gemini Models: window 0"));
    assert!(row.provider_message.contains("window 0"));
}

#[tokio::test]
async fn recovered_quota_releases_parked_work_and_shorter_reset_updates_deadline() {
    let (_dir, db) = open_db();
    let observed = now();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "quota recovery");
    let exec = create_ready_chore_execution(&db, &task.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pre_start_failure_count=2, transient_failure_count=3 WHERE id=?1",
            [&exec.id],
        )
        .unwrap();
    db.record_quota_snapshot(
        &quota_snapshot(observed, &[(100.0, Some(observed + 7200), true)]),
        observed,
    )
    .unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&exec.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    db.record_quota_snapshot(
        &quota_snapshot(observed + 1, &[(100.0, Some(observed + 600), true)]),
        observed + 1,
    )
    .unwrap();
    assert_eq!(
        db.get_execution(&exec.id).unwrap().dispatch_not_before.as_deref(),
        Some((observed + 600).to_string().as_str())
    );
    assert!(!db.list_ready_executions().unwrap().iter().any(|e| e.id == exec.id));
    assert_eq!(
        db.claim_execution_for_dispatch(&exec.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert_eq!(
        db.get_execution_driver_decision(&exec.id).unwrap().unwrap().reason,
        "allocation_wait"
    );
    let mut sub = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::ExecutionStatusChanged,
    ));
    db.record_quota_snapshot(&quota_snapshot(observed + 2, &[(0.0, None, true)]), observed + 2)
        .unwrap();
    let recovered = db.get_execution(&exec.id).unwrap();
    assert!(recovered.dispatch_not_before.is_none());
    let decision = db.get_execution_driver_decision(&exec.id).unwrap().unwrap();
    assert_ne!(decision.reason, "allocation_wait");
    assert_eq!(decision.driver.as_deref(), Some("agy"));
    assert_eq!(recovered.pre_start_failure_count, 2);
    assert_eq!(recovered.transient_failure_count, 3);
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), sub.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event, boss_event_bus::Event::ExecutionStatusChanged { execution_id, .. } if execution_id == exec.id)
    );
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == exec.id));
    assert_eq!(
        db.claim_execution_for_dispatch(&exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn recovery_preserves_pins_other_driver_holds_and_unrelated_backoffs() {
    let (_dir, db) = open_db();
    let observed = now();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "pinned quota");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='claude' WHERE id=?1", [&task.id])
        .unwrap();
    let pinned = create_ready_chore_execution(&db, &task.id);
    db.record_driver_exhaustion("claude", "failed", &quota(Some(observed + 3600)), observed)
        .unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&pinned.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    let prior = db.get_execution(&pinned.id).unwrap();
    let mut delayed = Vec::new();
    for source in ["provider_rate_limit", "failure_backoff"] {
        let task = create_test_chore(&db, &product.id, source);
        let exec = create_ready_chore_execution(&db, &task.id);
        db.connect().unwrap().execute("UPDATE work_executions SET dispatch_not_before=?2, dispatch_not_before_source=?3, dispatch_wait_reason=?3 WHERE id=?1", params![exec.id, (observed + 9000).to_string(), source]).unwrap();
        delayed.push(db.get_execution(&exec.id).unwrap());
    }
    db.record_quota_snapshot(&quota_snapshot(observed, &[(100.0, None, true)]), observed)
        .unwrap();
    db.record_quota_snapshot(&quota_snapshot(observed + 1, &[(0.0, None, true)]), observed + 1)
        .unwrap();
    let after = db.get_execution(&pinned.id).unwrap();
    assert_eq!(after.dispatch_not_before, prior.dispatch_not_before);
    assert_eq!(
        db.claim_execution_for_dispatch(&pinned.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    for before in delayed {
        let after = db.get_execution(&before.id).unwrap();
        assert_eq!(after.dispatch_not_before, before.dispatch_not_before);
        assert_eq!(after.dispatch_wait_reason, before.dispatch_wait_reason);
        assert_eq!(
            db.claim_execution_for_dispatch(&before.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
    }
}
