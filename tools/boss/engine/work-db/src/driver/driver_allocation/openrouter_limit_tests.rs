use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product, open_db};
use boss_engine_driver::{AgentDriver, OpencodeBedrockDriver, opencode::OPENROUTER_PROFILE};
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_DRIVER_QUOTA, DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
};

fn pinned(db: &WorkDb, product: &str, title: &str) -> WorkExecution {
    let task = create_test_chore_manual(db, product, title);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='openrouter' WHERE id=?1", [&task.id])
        .unwrap();
    create_ready_chore_execution(db, &task.id)
}

fn wait_source(db: &WorkDb, execution: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [execution],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn openrouter_allocation_serializes_pins_and_releases_the_wait_without_affecting_bedrock() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let bedrock = db.bedrock_concurrency_status().unwrap();
    let split = db.get_driver_traffic_split().unwrap();
    assert_eq!(split.share_for("openrouter"), None);
    let first = pinned(&db, &product.id, "first trial worker");
    let second = pinned(&db, &product.id, "second trial worker");
    assert_eq!(first.driver.as_deref(), Some("openrouter"));
    assert_eq!(second.driver.as_deref(), Some("openrouter"));
    assert!(matches!(
        db.claim_execution_for_dispatch(&first.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert!(!matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(
        wait_source(&db, &second.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY)
    );
    // An explicit repeated claim must not consume a second slot.
    assert!(!matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(db.get_execution(&second.id).unwrap().status, ExecutionStatus::Ready);
    assert_eq!(db.bedrock_concurrency_status().unwrap(), bedrock);
    for status in ["running", "waiting_human"] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status=?2 WHERE id=?1",
                params![first.id, status],
            )
            .unwrap();
        assert!(
            db.refresh_execution_driver_decision(&second.id)
                .unwrap_err()
                .is::<DriverAllocationWait>()
        );
        assert_eq!(
            wait_source(&db, &second.id).as_deref(),
            Some(DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY)
        );
    }
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&first.id])
        .unwrap();
    let admitted = db.refresh_execution_driver_decision(&second.id).unwrap().unwrap();
    assert_eq!(admitted.driver.as_deref(), Some("openrouter"));
    assert!(wait_source(&db, &second.id).is_none());
    assert!(matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(db.bedrock_concurrency_status().unwrap(), bedrock);
    assert_eq!(db.get_driver_traffic_split().unwrap(), split);
}

#[test]
fn openrouter_provider_failures_requeue_with_an_independent_thirty_minute_hold() {
    for class in [
        "authentication",
        "credits_exhausted",
        "rate_limited",
        "no_compliant_provider",
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let live = pinned(&db, &product.id, class);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status='running', transient_failure_count=2 WHERE id=?1",
                [&live.id],
            )
            .unwrap();
        let bedrock = db.bedrock_concurrency_status().unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let signal = OpencodeBedrockDriver::for_profile(&OPENROUTER_PROFILE)
            .extract_provider_limit(&format!("boss_openrouter_error={class}"), now)
            .unwrap();
        let successor = db
            .requeue_provider_limit(&live.id, "openrouter", &signal, now, &signal.provider_message)
            .unwrap()
            .successor()
            .unwrap();
        assert_eq!(successor.transient_failure_count, 2);
        assert_eq!(db.get_execution(&live.id).unwrap().status, ExecutionStatus::Orphaned);
        assert_eq!(
            wait_source(&db, &successor.id).as_deref(),
            Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA)
        );
        assert!(!matches!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Won
        ));
        let availability = db.driver_availability().unwrap();
        let held = availability
            .blocked
            .iter()
            .find(|block| block.driver == "openrouter")
            .unwrap();
        assert_eq!(held.until_epoch_s, now + 1800);
        assert_eq!(held.provider_message, signal.provider_message);
        assert!(!availability.blocked.iter().any(|block| block.driver == "bedrock"));
        assert_eq!(db.bedrock_concurrency_status().unwrap(), bedrock);
        // Clear the stored hold through the normal operator recovery API.
        db.clear_driver_refusal("openrouter").unwrap();
        assert!(wait_source(&db, &successor.id).is_none());
        assert!(matches!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Won
        ));
        let next = pinned(&db, &product.id, "next pinned trial");
        assert_eq!(
            wait_source(&db, &next.id).as_deref(),
            Some(DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY)
        );
    }
}

#[test]
fn openrouter_missing_key_hold_is_visible_without_a_traffic_share() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
        "openrouter",
        "OpenRouter API key is missing or empty",
    ))
    .unwrap();
    let waiting = pinned(&db, &product.id, "missing key");
    let availability = db.driver_availability().unwrap();
    assert!(
        availability
            .blocked
            .iter()
            .any(|block| block.driver == "openrouter" && block.credentials)
    );
    assert_eq!(availability.effective, Some(availability.configured));
    assert!(!matches!(
        db.claim_execution_for_dispatch(&waiting.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let failure = db.driver_credential_failures().unwrap().remove("openrouter").unwrap();
    assert!(
        db.clear_driver_credential_failure("openrouter", &failure.generation)
            .unwrap()
    );
    assert!(
        !db.driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|block| block.driver == "openrouter")
    );
    assert!(wait_source(&db, &waiting.id).is_none());
}

#[test]
fn openrouter_local_only_and_launch_scope_survive_general_gate_rollback() {
    let (_dir, db) = open_db();
    db.set_metadata("local_only_driver_host_placement", "false").unwrap();
    assert!(db.driver_requires_local_host("openrouter").unwrap());
    let product = create_test_product(&db);
    let _gate = boss_engine_driver::test_support::restricted_posture_gate_override(false);
    let task = create_test_chore_manual(&db, &product.id, "restricted trial");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='openrouter' WHERE id=?1", [&task.id])
        .unwrap();
    let progression = decide_execution_driver(&db.connect().unwrap(), &task.id, ExecutionKind::Progression).unwrap();
    assert_ne!(progression.driver.as_deref(), Some("openrouter"));
    let _off = boss_engine_driver::test_support::openrouter::enabled(false);
    // Allocation drops an ineligible pin and chooses an eligible driver;
    // disabling the trial must therefore remove OpenRouter from that choice.
    let disabled =
        decide_execution_driver(&db.connect().unwrap(), &task.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_ne!(disabled.driver.as_deref(), Some("openrouter"));
}

#[test]
fn openrouter_budget_holds_pinned_runs_and_releases_on_raise_or_kill_switch() {
    use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_BUDGET;

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_metadata(crate::METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD, "0")
        .unwrap();
    let first = pinned(&db, &product.id, "budget held first");
    assert!(!matches!(
        db.claim_execution_for_dispatch(&first.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(
        wait_source(&db, &first.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_OPENROUTER_BUDGET)
    );

    db.set_openrouter_weekly_budget_usd(10).unwrap();
    assert!(matches!(
        db.claim_execution_for_dispatch(&first.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&first.id])
        .unwrap();

    let second = pinned(&db, &product.id, "budget held second");
    db.set_metadata(crate::METADATA_KEY_OPENROUTER_WEEKLY_BUDGET_USD, "0")
        .unwrap();
    assert!(!matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(
        wait_source(&db, &second.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_OPENROUTER_BUDGET)
    );

    db.set_openrouter_weekly_budget_enforcement(false).unwrap();
    assert!(matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
}
