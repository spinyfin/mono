use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::*;

#[test]
fn credential_hold_reroutes_and_never_admits_an_item_as_a_probe() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 50, 0, 50))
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
    let conn = db.connect().unwrap();
    assert!(crate::driver_exhaustion::available_drivers_for_review_pool(&conn, &["agy"], Some("probe")).is_err());
    drop(conn);
    assert!(
        db.driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|block| block.driver == "agy" && block.credentials)
    );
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
