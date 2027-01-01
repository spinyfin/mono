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
    assert_eq!(split.share_for("openrouter"), Some(0));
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

fn pinned_model(db: &WorkDb, product: &str, title: &str, model: &str) -> WorkExecution {
    let task = create_test_chore_manual(db, product, title);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver='openrouter', model_override=?2 WHERE id=?1",
            params![task.id, model],
        )
        .unwrap();
    create_ready_chore_execution(db, &task.id)
}

fn finish(db: &WorkDb, execution: &WorkExecution) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='completed' WHERE id=?1",
            [&execution.id],
        )
        .unwrap();
}

fn openrouter_signal(class: &str, now: i64) -> boss_engine_driver::ProviderLimitSignal {
    OpencodeBedrockDriver::for_profile(&OPENROUTER_PROFILE)
        .extract_provider_limit(&format!("boss_openrouter_error={class}"), now)
        .unwrap()
}

#[test]
fn openrouter_provider_failures_requeue_with_an_independent_thirty_minute_hold() {
    for class in ["authentication", "credits_exhausted", "forbidden"] {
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
        let signal = openrouter_signal(class, now);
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
fn openrouter_throttle_and_host_refusals_hold_only_the_model_that_failed() {
    use boss_engine_driver::opencode::openrouter_models::{DEEPSEEK_FLASH_MODEL, ERGO_MODEL};

    for class in [
        "rate_limited",
        "no_compliant_provider",
        "unapproved_provider",
        "unverified_provider",
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let live = pinned_model(&db, &product.id, class, ERGO_MODEL);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status='running', transient_failure_count=2 WHERE id=?1",
                [&live.id],
            )
            .unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let signal = openrouter_signal(class, now);
        let successor = db
            .requeue_provider_limit(&live.id, "openrouter", &signal, now, &signal.provider_message)
            .unwrap()
            .successor()
            .unwrap();
        assert_eq!(
            wait_source(&db, &successor.id).as_deref(),
            Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA)
        );
        assert!(!matches!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Won
        ));
        let availability = db.driver_availability().unwrap();
        assert!(
            !availability.blocked.iter().any(|block| block.driver == "openrouter"),
            "{class}: a model hold must not block the OpenRouter driver"
        );
        assert!(
            availability
                .exclusions
                .iter()
                .any(|exclusion| { exclusion.contains(ERGO_MODEL) && exclusion.contains(&signal.provider_message) }),
            "{class}: active model hold must appear in driver_availability exclusions: {:?}",
            availability.exclusions
        );
        let held = &db.list_driver_exhaustion().unwrap()["openrouter"];
        assert!(held.until_epoch_s <= now, "{class}");
        let model_hold = held.model_holds.get(ERGO_MODEL).unwrap();
        assert_eq!(model_hold.until_epoch_s, now + 1800);
        assert_eq!(model_hold.provider_message, signal.provider_message);
        assert!(!held.model_holds.contains_key(DEEPSEEK_FLASH_MODEL));
        let shares = [
            boss_protocol::DRIVER_SLUG_OPENROUTER,
            boss_protocol::DRIVER_SLUG_OPENROUTER_ERGO,
        ];
        let filtered =
            crate::driver_exhaustion::available_drivers_with_model(&db.connect().unwrap(), &shares, None, None)
                .unwrap();
        assert_eq!(filtered.available, [boss_protocol::DRIVER_SLUG_OPENROUTER], "{class}");

        let deepseek = pinned(&db, &product.id, "deepseek after ergo hold");
        assert!(
            matches!(
                db.claim_execution_for_dispatch(&deepseek.id).unwrap(),
                DispatchClaimOutcome::Won
            ),
            "{class}: DeepSeek must still launch while Ergo is held"
        );
        finish(&db, &deepseek);
        assert!(!matches!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Won
        ));
        db.clear_driver_refusal("openrouter").unwrap();
        assert!(wait_source(&db, &successor.id).is_none());
        assert!(matches!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Won
        ));
    }
}

#[test]
fn openrouter_model_holds_block_the_driver_when_the_kill_switch_is_off() {
    use boss_engine_driver::opencode::openrouter_models::ERGO_MODEL;

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let live = pinned_model(&db, &product.id, "ergo", ERGO_MODEL);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', transient_failure_count=2 WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let signal = openrouter_signal("rate_limited", now);
    db.requeue_provider_limit(&live.id, "openrouter", &signal, now, &signal.provider_message)
        .unwrap();
    let deepseek = pinned(&db, &product.id, "deepseek while flag on");
    assert!(matches!(
        db.claim_execution_for_dispatch(&deepseek.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    finish(&db, &deepseek);

    db.set_metadata(boss_feature_flags::OPENROUTER_MODEL_SCOPED_HOLDS_FLAG, "false")
        .unwrap();
    let next = pinned(&db, &product.id, "deepseek after flag off");
    assert!(!matches!(
        db.claim_execution_for_dispatch(&next.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(
        wait_source(&db, &next.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA)
    );
    let held = db
        .driver_availability()
        .unwrap()
        .blocked
        .into_iter()
        .find(|block| block.driver == "openrouter")
        .unwrap();
    assert_eq!(held.until_epoch_s, now + 1800);
}

#[test]
fn openrouter_model_hold_never_enters_probe_lifecycle_and_survives_other_model_launch() {
    use boss_engine_driver::opencode::openrouter_models::{DEEPSEEK_FLASH_MODEL, ERGO_MODEL};

    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let live = pinned_model(&db, &product.id, "ergo", ERGO_MODEL);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', transient_failure_count=2 WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let signal = openrouter_signal("rate_limited", now);
    db.requeue_provider_limit(&live.id, "openrouter", &signal, now, &signal.provider_message)
        .unwrap();

    // Claim and actually start a DeepSeek run.
    let deepseek = pinned(&db, &product.id, "deepseek");
    assert!(matches!(
        db.claim_execution_for_dispatch(&deepseek.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', started_at=?2 WHERE id=?1",
            params![deepseek.id, (now + 1).to_string()],
        )
        .unwrap();

    // No driver-wide probe hold should have been installed.
    let entry = &db.list_driver_exhaustion().unwrap()["openrouter"];
    assert!(entry.probe_execution_id.is_none());
    assert!(entry.until_epoch_s <= now);
    assert!(entry.model_holds.contains_key(ERGO_MODEL));
    assert!(!entry.model_holds.contains_key(DEEPSEEK_FLASH_MODEL));

    // Reconcile after DRIVER_PROBE_HOLD_SECS has elapsed; Ergo's hold must remain.
    let later = now + crate::DRIVER_PROBE_HOLD_SECS + 10;
    let (reconciled, _) = crate::driver::driver_exhaustion::reconcile_view_at(&db.connect().unwrap(), later).unwrap();
    let after = &reconciled["openrouter"];
    assert!(after.probe_execution_id.is_none());
    assert_eq!(after.model_holds[ERGO_MODEL].until_epoch_s, now + 1800);

    // Finish the first DeepSeek run and confirm another DeepSeek run is admitted.
    finish(&db, &deepseek);
    let second_deepseek = pinned(&db, &product.id, "deepseek second");
    assert!(matches!(
        db.claim_execution_for_dispatch(&second_deepseek.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let availability = db.driver_availability().unwrap();
    assert!(!availability.blocked.iter().any(|block| block.driver == "openrouter"));
    assert!(availability.exclusions.iter().any(|e| e.contains(ERGO_MODEL)));
}

#[test]
fn openrouter_records_throttle_driver_wide_when_the_kill_switch_is_off() {
    let (_dir, db) = open_db();
    db.set_metadata(boss_feature_flags::OPENROUTER_MODEL_SCOPED_HOLDS_FLAG, "false")
        .unwrap();
    let product = create_test_product(&db);
    let live = pinned(&db, &product.id, "unpinned throttle");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', transient_failure_count=2 WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let signal = openrouter_signal("rate_limited", now);
    let successor = db
        .requeue_provider_limit(&live.id, "openrouter", &signal, now, &signal.provider_message)
        .unwrap()
        .successor()
        .unwrap();
    assert_eq!(
        wait_source(&db, &successor.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA)
    );
    let held = db
        .driver_availability()
        .unwrap()
        .blocked
        .into_iter()
        .find(|block| block.driver == "openrouter")
        .unwrap();
    assert_eq!(held.until_epoch_s, now + 1800);
    let next = pinned_model(
        &db,
        &product.id,
        "ergo while driver held",
        boss_engine_driver::opencode::openrouter_models::ERGO_MODEL,
    );
    assert!(!matches!(
        db.claim_execution_for_dispatch(&next.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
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

#[test]
fn the_worker_maximum_admits_up_to_the_stored_number_and_lowering_it_stops_nothing() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let setting = db.openrouter_max_workers().unwrap();
    assert_eq!((setting.max_workers, setting.upper_bound), (1, 8));
    for refused in [0, 9] {
        assert!(db.set_openrouter_max_workers(refused).is_err(), "{refused}");
    }
    let claims = |execution: &WorkExecution| {
        matches!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        )
    };
    let finish = |execution: &WorkExecution| {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status='completed' WHERE id=?1",
                [&execution.id],
            )
            .unwrap();
    };
    let first = pinned(&db, &product.id, "first");
    let second = pinned(&db, &product.id, "second");
    let third = pinned(&db, &product.id, "third");
    assert!(claims(&first));
    assert!(!claims(&second));

    assert_eq!(db.set_openrouter_max_workers(2).unwrap(), 1);
    // The raise releases the parked row without another trigger.
    assert!(wait_source(&db, &second.id).is_none());
    assert!(claims(&second));
    assert!(!claims(&third));

    let live = |execution: &WorkExecution| db.get_execution(&execution.id).unwrap().status;
    let before = [live(&first), live(&second)];
    assert_eq!(db.set_openrouter_max_workers(1).unwrap(), 2);
    assert_eq!([live(&first), live(&second)], before);
    finish(&first);
    assert!(!claims(&third), "one live worker already fills the lowered maximum");
    assert_eq!(live(&third), ExecutionStatus::Ready);
    assert_eq!(
        wait_source(&db, &third.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY)
    );
    finish(&second);
    db.refresh_execution_driver_decision(&third.id).unwrap();
    assert!(claims(&third));
}

#[test]
fn allocated_work_over_the_maximum_waits_instead_of_moving_to_another_driver() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let split = DriverTrafficSplit {
        openrouter: 50,
        ..DriverTrafficSplit::new(0, 50, 0, 0)
    };
    db.set_driver_traffic_split(split).unwrap();
    // Bucketing hashes a random id, so create until two rows land on OpenRouter.
    let allocated: Vec<WorkExecution> = (0..200)
        .map(|index| {
            let task = create_test_chore_manual(&db, &product.id, format!("small {index}"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET reasoning='standard', effort_level='small' WHERE id=?1",
                    [&task.id],
                )
                .unwrap();
            create_ready_chore_execution(&db, &task.id)
        })
        .filter(|execution| execution.driver.as_deref() == Some("openrouter"))
        .take(2)
        .collect();
    let [first, second] = allocated.as_slice() else {
        panic!("two rows should land on a 50% share");
    };
    assert!(matches!(
        db.claim_execution_for_dispatch(&first.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert!(!matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let waiting = db.get_execution(&second.id).unwrap();
    assert_eq!(waiting.status, ExecutionStatus::Ready);
    // A waiting row carries no driver: it was not handed to another one.
    assert_eq!(waiting.driver, None);
    assert_eq!(
        wait_source(&db, &second.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY)
    );

    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&first.id])
        .unwrap();
    db.refresh_execution_driver_decision(&second.id).unwrap();
    assert!(matches!(
        db.claim_execution_for_dispatch(&second.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(
        db.get_execution(&second.id).unwrap().driver.as_deref(),
        Some("openrouter")
    );
}
