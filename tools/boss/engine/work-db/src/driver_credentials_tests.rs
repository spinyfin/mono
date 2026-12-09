use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::*;

#[test]
fn credential_hold_reroutes_and_never_admits_an_item_as_a_probe() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::with_agy_3p(0, 50, 0, 25, 25))
        .unwrap();
    db.record_driver_credential_failure(&DriverCredentialsUnavailable::new("agy", "sign in"))
        .unwrap();
    let product = create_test_product(&db);
    for index in 0..20 {
        let task = create_test_chore(&db, &product.id, format!("credential routing {index}"));
        let execution = create_ready_chore_execution(&db, &task.id);
        let decision = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some("claude"));
        assert!(
            db.check_provider_before_launch(&execution.id, "agy")
                .unwrap_err()
                .is::<DriverAllocationWait>()
        );
        let ready = db.get_execution(&execution.id).unwrap();
        assert_eq!(ready.pre_start_failure_count, 0);
        assert_eq!(ready.transient_failure_count, 0);
    }
    let task = create_test_chore(&db, &product.id, "pinned third party");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy-3p' WHERE id=?1", [&task.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &task.id);
    let wait = db.refresh_execution_driver_decision(&execution.id).unwrap_err();
    assert!(wait.downcast_ref::<DriverAllocationWait>().unwrap().credentials);
    assert!(
        db.check_provider_before_launch(&execution.id, "agy-3p")
            .unwrap_err()
            .is::<DriverAllocationWait>()
    );
    let conn = db.connect().unwrap();
    assert!(crate::driver_exhaustion::available_drivers_for_review_pool(&conn, &["agy"], Some("probe")).is_err());
    assert!(
        crate::driver_exhaustion::available_drivers_for_review_pool(&conn, &["agy-3p"], Some("probe"))
            .unwrap_err()
            .is::<DriverAllocationWait>()
    );
    drop(conn);
    assert!(
        db.driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|block| block.driver == "agy" && block.credentials)
    );
    let availability = db.driver_availability().unwrap();
    assert!(
        availability
            .blocked
            .iter()
            .any(|block| block.driver == "agy-3p" && block.credentials)
    );
    assert_eq!(availability.effective.unwrap().agy_3p, 0);
    let generation = db.driver_credential_failures().unwrap()["agy"].generation.clone();
    db.clear_driver_credential_failure("agy", &generation).unwrap();
    for driver in ["agy", "agy-3p"] {
        db.check_provider_before_launch(&execution.id, driver).unwrap();
    }
    assert!(db.driver_availability().unwrap().blocked.is_empty());
}

#[test]
fn credential_recovery_preserves_retries_and_stale_probe_cannot_clear_new_failure() {
    let (dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 0, 100))
        .unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "credentials");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.connect().unwrap().execute(
        "UPDATE work_executions SET status='running', pre_start_failure_count=2, transient_failure_count=3 WHERE id=?1",
        [&execution.id],
    ).unwrap();
    let failure = DriverCredentialsUnavailable::new("agy", "missing login");
    db.record_driver_credential_failure(&failure).unwrap();
    let old_generation = db.driver_credential_failures().unwrap()["agy"].generation.clone();
    db.defer_credential_launch(&execution.id, "agy").unwrap();
    let waiting = db.get_execution(&execution.id).unwrap();
    assert_eq!(waiting.status, ExecutionStatus::Ready);
    assert_eq!(
        (waiting.pre_start_failure_count, waiting.transient_failure_count),
        (2, 3)
    );
    assert!(waiting.dispatch_wait_reason.unwrap().contains("credentials"));
    assert_eq!(db.count_recent_terminal_executions(&task.id, 0, None).unwrap(), 0);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );

    db.record_driver_credential_failure(&failure).unwrap();
    assert!(!db.clear_driver_credential_failure("agy", &old_generation).unwrap());
    let generation = db.driver_credential_failures().unwrap()["agy"].generation.clone();
    let reopened = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    assert_eq!(
        reopened.driver_credential_failures().unwrap()["agy"].generation,
        generation
    );
    assert!(db.clear_driver_credential_failure("agy", &generation).unwrap());
    let recovered = db.get_execution(&execution.id).unwrap();
    assert!(recovered.dispatch_not_before.is_none());
    assert_eq!(
        (recovered.pre_start_failure_count, recovered.transient_failure_count),
        (2, 3)
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn kill_switch_ignores_holds_without_forgetting_them() {
    let (_dir, db) = open_db();
    db.record_driver_credential_failure(&DriverCredentialsUnavailable::new("agy", "missing login"))
        .unwrap();
    db.set_driver_credential_availability(false).unwrap();
    assert!(db.driver_credential_failures().unwrap().is_empty());
    assert!(db.driver_availability().unwrap().blocked.is_empty());
    db.set_driver_credential_availability(true).unwrap();
    assert!(db.driver_credential_failures().unwrap().contains_key("agy"));
}

#[test]
fn kill_switch_closes_sign_in_attentions_and_refiles_them_when_reenabled() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "credentials");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&task.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_credential_launch_failure(
        &execution.id,
        &anyhow::Error::new(DriverCredentialsUnavailable::new("agy", "missing login")),
    )
    .unwrap();
    assert!(
        db.list_attention_items(&execution.id)
            .unwrap()
            .iter()
            .any(|item| item.kind == DRIVER_CREDENTIAL_ATTENTION_KIND && item.status == "open")
    );
    db.set_driver_credential_availability(false).unwrap();
    assert!(
        db.list_attention_items(&execution.id)
            .unwrap()
            .iter()
            .all(|item| item.kind != DRIVER_CREDENTIAL_ATTENTION_KIND || item.status == "resolved")
    );
    db.set_driver_credential_availability(true).unwrap();
    assert!(
        db.list_attention_items(&execution.id)
            .unwrap()
            .iter()
            .any(|item| item.kind == DRIVER_CREDENTIAL_ATTENTION_KIND && item.status == "open")
    );
}

#[test]
fn startup_does_not_reopen_resolved_attentions_and_reenable_skips_rerouted_or_finished() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let mut ids = Vec::new();
    for title in ["still waiting", "finished", "rerouted"] {
        let task = create_test_chore(&db, &product.id, title);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET driver='agy-3p' WHERE id=?1", [&task.id])
            .unwrap();
        let execution = create_ready_chore_execution(&db, &task.id);
        db.record_credential_launch_failure(
            &execution.id,
            &anyhow::Error::new(DriverCredentialsUnavailable::new("agy", "sign in")),
        )
        .unwrap();
        db.defer_credential_launch(&execution.id, "agy-3p").unwrap();
        ids.push((task.id, execution.id));
    }
    db.set_driver_credential_availability(false).unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&ids[1].1])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='claude' WHERE id=?1", [&ids[2].0])
        .unwrap();
    db.set_driver_credential_availability(true).unwrap();
    assert!(
        db.list_attention_items(&ids[0].1)
            .unwrap()
            .iter()
            .any(|item| item.status == "open")
    );
    for (_, id) in &ids[1..] {
        assert!(
            db.list_attention_items(id)
                .unwrap()
                .iter()
                .all(|item| item.status == "resolved")
        );
    }
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_attention_items SET status='resolved', resolved_at='2026-01-01' WHERE execution_id=?1",
            [&ids[0].1],
        )
        .unwrap();
    for _ in 0..2 {
        db.set_driver_credential_availability(true).unwrap();
    }
    for (_, id) in &ids {
        assert!(
            db.list_attention_items(id)
                .unwrap()
                .iter()
                .all(|item| item.status == "resolved")
        );
    }
}
