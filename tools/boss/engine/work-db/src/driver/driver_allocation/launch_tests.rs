use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_chore_manual, create_test_product, open_db,
};
use boss_protocol::{CreateExecutionInput, ExecutionStatus};

#[test]
fn legacy_split_opens_agy_at_its_configured_share() {
    let (_dir, db) = open_db();
    db.set_metadata(
        METADATA_KEY_DRIVER_TRAFFIC_SPLIT,
        r#"{"grok":35,"claude":10,"codex":20,"agy":35}"#,
    )
    .unwrap();
    let split = db.get_driver_traffic_split().unwrap();
    assert_eq!(split.agy, 35);
    let eligible = eligible_drivers_for(&TaskKind::Chore, &ExecutionKind::ChoreImplementation, None, false);
    let mut counts = std::collections::BTreeMap::new();
    for i in 0..10_000 {
        let driver = allocate_among(split, &format!("launch-sample-{i}"), &TaskKind::Chore, &eligible).unwrap();
        *counts.entry(driver).or_insert(0) += 1;
    }
    assert!((3300..3700).contains(&counts["agy"]), "{counts:?}");
    let product = create_test_product(&db);
    let actual = super::tests::allocated_drivers(&db, &product.id, 200);
    assert!(actual.iter().any(|driver| driver.as_deref() == Some("agy")));
}

#[test]
fn zero_share_reallocates_queued_work_and_records_the_exclusion() {
    let (dir, db) = open_db();
    let mut split = DriverTrafficSplit::new(0, 0, 0, 100);
    db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "zero share gate");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        db.get_execution_driver_decision(&execution.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("agy")
    );
    assert_eq!(
        db.get_execution(&execution.id).unwrap().driver.as_deref(),
        Some("agy"),
        "allocation copies the chosen driver onto the execution before spawn"
    );

    split = DriverTrafficSplit::new(54, 16, 30, 0);
    db.set_driver_traffic_split(split).unwrap();
    drop(db);
    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    assert_eq!(db.get_driver_traffic_split().unwrap(), split);
    assert!(matches!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.driver.as_deref(), Some("agy"));
    assert_eq!(
        db.get_execution(&execution.id).unwrap().driver,
        decision.driver,
        "revalidation before launch updates the execution's allocated driver"
    );
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(
        snapshot["exclusions"],
        serde_json::json!([
            "agy excluded: 0% share",
            "agy-3p excluded: 0% share",
            "kiro excluded: 0% share",
            "bedrock excluded: 0% share"
        ])
    );
    assert!(snapshot.get("launch_enabled").is_none());
    let actual = super::tests::allocated_drivers(&db, &product.id, 200);
    assert!(actual.iter().all(|driver| driver.as_deref() != Some("agy")));
}

#[test]
fn zero_share_preserves_explicit_canaries() {
    let (_dir, db) = open_db();
    let split = DriverTrafficSplit::new(54, 16, 30, 0);
    db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&db);
    let chore = crate::test_support::create_test_chore_manual(&db, &product.id, "explicit canary");
    let decision =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_ne!(decision.driver.as_deref(), Some("agy"));
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&chore.id])
        .unwrap();
    let decision =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_eq!(decision.reason, REASON_EXPLICIT);
    assert_eq!(decision.driver.as_deref(), Some("agy"));
}

fn decision_snapshot(db: &WorkDb, execution_id: &str) -> serde_json::Value {
    let raw: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
            [execution_id],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn insertion_records_zero_share_exclusions() {
    let (_dir, db) = open_db();
    let split = DriverTrafficSplit::new(54, 16, 30, 0);
    db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&db);
    let chore = crate::test_support::create_test_chore_manual(&db, &product.id, "agy at zero");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_ne!(decision.driver.as_deref(), Some("agy"));
    assert_eq!(decision.split_at_decision, Some(split));
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(
        snapshot["exclusions"],
        serde_json::json!([
            "agy excluded: 0% share",
            "agy-3p excluded: 0% share",
            "kiro excluded: 0% share",
            "bedrock excluded: 0% share"
        ])
    );
}

#[test]
fn claim_records_a_failed_decision_when_every_eligible_driver_is_at_zero() {
    let (_dir, db) = open_db();
    let mut split = DriverTrafficSplit::new(0, 0, 0, 100);
    db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "queued then unfunded kind");
    // A model restriction to Claude is not a capability pin: zero still
    // means off for ordinary work, even if only one driver owns the model.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            model_override: Some("opus".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    split = DriverTrafficSplit::new(0, 0, 100, 0);
    db.set_driver_traffic_split(split).unwrap();
    let err = db.claim_execution_for_dispatch(&execution.id).unwrap_err();
    assert!(err.downcast_ref::<DriverAllocationRefused>().is_some(), "{err}");
    assert!(err.to_string().contains("claude excluded: 0% share"), "{err}");
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_FAILED);
    assert_eq!(decision.driver, None);
    assert_eq!(decision.split_at_decision, Some(split));
    let snapshot = decision_snapshot(&db, &execution.id);
    assert!(
        snapshot["exclusions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "claude excluded: 0% share"),
        "{snapshot}"
    );
}

#[test]
fn dispatch_claim_reallocates_a_driver_disabled_while_queued_even_after_restart() {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
        .unwrap();
    let chore = create_test_chore(&db, &product.id, "queued before share change");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        db.get_execution_driver_decision(&execution.id)
            .unwrap()
            .unwrap()
            .driver
            .as_deref(),
        Some("grok")
    );
    let current = DriverTrafficSplit::new(0, 50, 50, 0);
    db.set_driver_traffic_split(current).unwrap();
    drop(db);
    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    assert_eq!(db.get_driver_traffic_split().unwrap(), current);
    assert!(matches!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.driver.as_deref(), Some("grok"));
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_eq!(decision.split_at_decision, Some(current));
}

#[test]
fn every_dispatch_kind_respects_zero_share_or_its_explicit_pool_policy() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        for kind in ExecutionKind::ALL {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
                .unwrap();
            let chore = create_test_chore(&db, &product.id, "queued dispatch");
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&chore.id)
                        .kind(kind.clone())
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
                .unwrap();
            assert!(matches!(
                db.claim_execution_for_dispatch(&execution.id).unwrap(),
                DispatchClaimOutcome::Won
            ));
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            let (expected_reason, expected_driver) = match kind {
                ExecutionKind::PrReview => (REASON_POOL, "claude"),
                ExecutionKind::PrReviewGuide => (REASON_POOL, "codex"),
                ExecutionKind::AutomationTriage => (REASON_ALLOCATION, "codex"),
                ExecutionKind::CiRemediation | ExecutionKind::ConflictResolution => (REASON_CAPABILITY, "claude"),
                ExecutionKind::AnswerAgent
                | ExecutionKind::ChoreImplementation
                | ExecutionKind::InvestigationImplementation
                | ExecutionKind::ProductDesign
                | ExecutionKind::ProjectDesign
                | ExecutionKind::Progression
                | ExecutionKind::RevisionImplementation
                | ExecutionKind::TaskImplementation => (REASON_ALLOCATION, "codex"),
            };
            assert_eq!(decision.reason, expected_reason, "{kind}");
            assert_eq!(decision.driver.as_deref(), Some(expected_driver), "{kind}");
        }
    }
}

#[test]
fn kill_switch_off_pins_triage_to_the_previous_claude_pool() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    db.set_metadata("unpin_automation_triage", "false").unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "queued triage");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::AutomationTriage)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_POOL);
    assert_eq!(decision.driver.as_deref(), Some("claude"));

    db.set_metadata("unpin_automation_triage", "true").unwrap();
    let unpinned = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::AutomationTriage)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let decision = db.get_execution_driver_decision(&unpinned.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert_eq!(decision.driver.as_deref(), Some("codex"));
}

#[test]
fn failed_reallocation_rolls_back_the_claim_and_records_the_failed_decision() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "disabled eligible driver");
    // A model restriction to Claude is not a capability pin: zero still
    // means off for ordinary work, even if only one driver owns the model.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            model_override: Some("opus".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let split = DriverTrafficSplit::new(100, 0, 0, 0);
    db.set_driver_traffic_split(split).unwrap();
    let err = db.claim_execution_for_dispatch(&execution.id).unwrap_err();
    assert!(err.to_string().contains("0 share"), "{err}");
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_FAILED);
    assert_eq!(decision.driver, None);
    assert_eq!(decision.split_at_decision, Some(split));
}

#[test]
fn revalidation_covers_legacy_and_missing_decisions_without_reassigning_live_reads() {
    for reason in [Some(REASON_LEGACY_PERCENTAGE), Some(REASON_DEFAULT), None] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
            .unwrap();
        let chore = create_test_chore(&db, &product.id, "old execution");
        let execution = create_ready_chore_execution(&db, &chore.id);
        {
            let conn = db.connect().unwrap();
            if let Some(reason) = reason {
                conn.execute(
                    "UPDATE execution_driver_decisions SET reason = ?1 WHERE execution_id = ?2",
                    params![reason, execution.id],
                )
                .unwrap();
            } else {
                conn.execute(
                    "DELETE FROM execution_driver_decisions WHERE execution_id = ?1",
                    [&execution.id],
                )
                .unwrap();
            }
        }
        let previous = db.get_execution_driver_decision(&execution.id).unwrap();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        assert_eq!(db.get_execution_driver_decision(&execution.id).unwrap(), previous);
        let refreshed = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(refreshed.reason, REASON_ALLOCATION);
        assert_eq!(refreshed.driver.as_deref(), Some("claude"));
    }
}

#[test]
fn an_unallocatable_task_does_not_stop_its_products_other_executions() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    // A model pin is an eligibility constraint, not a driver pin: "opus"
    // belongs to claude, which holds no share, so this row cannot be placed.
    let pinned = create_test_chore(&db, &product.id, "pinned to an unfunded driver's model");
    db.update_work_item(
        &pinned.id,
        boss_protocol::WorkItemPatch {
            model_override: Some("opus".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let other = create_test_chore(&db, &product.id, "unpinned");

    let result = db.reconcile_product_executions(&product.id).unwrap();
    assert!(result.created.iter().any(|e| e.work_item_id == other.id));
    let refused = result
        .created
        .iter()
        .find(|e| e.work_item_id == pinned.id)
        .expect("the offending row still gets an execution");
    let decision = db.get_execution_driver_decision(&refused.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_FAILED);
    assert_eq!(decision.driver, None);
    let other_decision = db
        .get_execution_driver_decision(&result.created.iter().find(|e| e.work_item_id == other.id).unwrap().id)
        .unwrap()
        .unwrap();
    assert_eq!(other_decision.driver.as_deref(), Some("codex"));

    // Claim revalidation refuses only the offending execution, with a typed error.
    let err = db.claim_execution_for_dispatch(&refused.id).unwrap_err();
    let refusal = err.downcast_ref::<DriverAllocationRefused>().expect("typed refusal");
    assert!(!refusal.to_string().is_empty());
}

#[test]
fn attention_sweep_keeps_the_banner_of_a_pre_start_failure_until_a_real_run_starts() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, &product.id, "refused at dispatch");
    let execution = create_ready_chore_execution(&db, &chore.id);

    // A terminal pre-start failure writes a failed bookkeeping run stamped
    // `started_at = now` in the same second as the bounce's banner stamp.
    db.record_pre_start_failure(&execution.id, "engine", None, "refused", &[])
        .unwrap();
    db.bounce_dispatch_failed_to_backlog(&chore.id, "driver_allocation_refused", "refused")
        .unwrap();
    let banner = |db: &WorkDb| -> Option<String> {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT dispatch_failed_reason FROM tasks WHERE id = ?1",
                [&chore.id],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert!(banner(&db).is_some());
    db.reconcile_stale_attention_signals().unwrap();
    assert_eq!(
        banner(&db).as_deref(),
        Some("driver_allocation_refused"),
        "a failed bookkeeping run is not evidence that anything started"
    );

    // A genuine later run start does clear it.
    db.connect()
        .unwrap()
        .execute(
        "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, started_at)
         VALUES ('run_real', ?1, 'worker', 'running', '1', CAST((SELECT CAST(dispatch_failed_at AS INTEGER) + 5 FROM tasks WHERE id = ?2) AS TEXT))",
        rusqlite::params![execution.id, chore.id],
    )
    .unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    assert_eq!(banner(&db), None);
}

#[test]
fn work_resumed_attention_survives_a_later_pre_start_failure() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, &product.id, "terminal error then refusal");
    let first = create_ready_chore_execution(&db, &chore.id);
    let second = create_ready_chore_execution(&db, &chore.id);
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_attention_items(id,execution_id,kind,status,title,body_markdown,created_at)
             VALUES ('att1',?1,'driver_terminal_error','open','fixture','','1')",
            rusqlite::params![first.id],
        )
        .unwrap();
    db.record_pre_start_failure(&second.id, "engine", None, "refused", &[])
        .unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    let status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM work_attention_items WHERE id='att1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status, "open", "a failed bookkeeping run is not a resumed run");
}

#[test]
fn driverless_revalidation_clears_only_unlaunched_identity() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "allocation withdrawal");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let conn = db.connect().unwrap();
    let failed = DriverDecision::allocation_failed(None);
    record_execution_driver_decision(&conn, &execution.id, &chore.id, &failed, &now_string(), &[]).unwrap();
    drop(conn);
    assert!(db.get_execution(&execution.id).unwrap().driver.is_none());
    db.record_execution_launch_config(&execution.id, "kiro", "opus", None)
        .unwrap();
    record_execution_driver_decision(
        &db.connect().unwrap(),
        &execution.id,
        &chore.id,
        &failed,
        &now_string(),
        &[],
    )
    .unwrap();
    assert_eq!(db.get_execution(&execution.id).unwrap().driver.as_deref(), Some("kiro"));
}

#[test]
fn bedrock_kill_switch_rechecks_queued_work_but_keeps_explicit_pins_and_saved_shares() {
    let (_dir, db) = open_db();
    let configured = DriverTrafficSplit {
        bedrock: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    db.set_driver_traffic_split(configured).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, &product.id, "Bedrock switch");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some("bedrock")
    );
    db.set_metadata("bedrock_traffic_allocation", "false").unwrap();
    assert!(decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).is_err());
    assert_eq!(db.get_driver_traffic_split().unwrap(), configured);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
        .unwrap();
    let pinned =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_eq!(pinned.reason, REASON_EXPLICIT);
    assert_eq!(pinned.driver.as_deref(), Some("bedrock"));
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver=NULL WHERE id=?1", [&chore.id])
        .unwrap();
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 50,
        ..DriverTrafficSplit::new(0, 50, 0, 0)
    })
    .unwrap();
    assert!(matches!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(
        db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
        Some("claude")
    );
    db.set_metadata("bedrock_traffic_allocation", "true").unwrap();
    db.set_driver_traffic_split(configured).unwrap();
    assert_eq!(
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation)
            .unwrap()
            .driver
            .as_deref(),
        Some("bedrock")
    );
}

fn enable_bedrock_trial(db: &WorkDb) {
    db.set_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, "true").unwrap();
}

fn trial_treatment_buckets() -> u8 {
    boss_feature_flags::route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
        .expect("production trial is collected")
        .treatment_buckets
}

fn enroll_trial_chore(db: &WorkDb, product_id: &str, prefix: &str, treatment: bool) -> boss_protocol::Task {
    let buckets = trial_treatment_buckets();
    for i in 0..400 {
        let chore = create_test_chore_manual(db, product_id, format!("{prefix} {i}"));
        let bucket = experiment_bucket(&chore.id, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG);
        let is_treatment = bucket < buckets;
        if is_treatment == treatment {
            return chore;
        }
    }
    panic!(
        "could not enroll a {} family in 400 draws",
        if treatment { "treatment" } else { "control" }
    );
}

#[test]
fn bedrock_opencode_trial_is_off_until_the_metadata_mirror_is_true() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial off", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.reason, REASON_TRIAL);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));

    db.set_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, "false").unwrap();
    let still_off =
        decide_execution_driver(&db.connect().unwrap(), &chore.id, ExecutionKind::ChoreImplementation).unwrap();
    assert_ne!(still_off.reason, REASON_TRIAL);
}

#[test]
fn bedrock_opencode_trial_sends_treatment_to_bedrock_at_zero_share() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial on", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_TRIAL);
    assert_eq!(decision.driver.as_deref(), Some("bedrock"));
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(
        snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(snapshot["trial_arm"], serde_json::json!("treatment"));
}

#[test]
fn bedrock_opencode_trial_control_arm_stays_on_the_traffic_split() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial control", false);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.reason, REASON_TRIAL);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(
        snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(snapshot["trial_arm"], serde_json::json!("control"));
}

#[test]
fn bedrock_opencode_trial_skips_investigation_reasoning() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial investigation", true);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET reasoning='investigation' WHERE id=?1", [&chore.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.reason, REASON_TRIAL);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));
}

#[test]
fn bedrock_opencode_trial_ignores_the_bedrock_traffic_allocation_kill_switch() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.set_metadata("bedrock_traffic_allocation", "false").unwrap();
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial kill switch", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_TRIAL);
    assert_eq!(decision.driver.as_deref(), Some("bedrock"));
}

#[test]
fn bedrock_opencode_trial_overflows_the_one_worker_cap() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    let first = enroll_trial_chore(&db, &product.id, "trial live", true);
    let live = create_ready_chore_execution(&db, &first.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let second = enroll_trial_chore(&db, &product.id, "trial overflow", true);
    let execution = create_ready_chore_execution(&db, &second.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_OVERFLOW);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(snapshot["bedrock_overflow"], serde_json::json!(true));
    assert_eq!(snapshot["overflow_from"], serde_json::json!("bedrock"));
    assert_eq!(
        snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(snapshot["trial_arm"], serde_json::json!("treatment"));
}

#[test]
fn bedrock_opencode_trial_falls_back_when_bedrock_credentials_are_held() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
        "bedrock", "sign in",
    ))
    .unwrap();
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial cred hold", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.reason, REASON_ALLOCATION_WAIT);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));
    assert!(decision.driver.is_some(), "{decision:?}");
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(
        snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(snapshot["trial_arm"], serde_json::json!("treatment"));
}

#[test]
fn bedrock_opencode_trial_falls_back_when_bedrock_quota_is_exhausted() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let reset = crate::driver_exhaustion_tests::now() + 3600;
    db.record_driver_exhaustion(
        "bedrock",
        "quota-hold",
        &crate::driver_exhaustion_tests::quota(Some(reset)),
        crate::driver_exhaustion_tests::now(),
    )
    .unwrap();
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial quota", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.reason, REASON_ALLOCATION_WAIT);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));
    assert!(decision.driver.is_some(), "{decision:?}");
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(snapshot["trial_arm"], serde_json::json!("treatment"));
}

#[test]
fn bedrock_opencode_trial_overflow_skips_a_held_fallback_for_a_healthy_one() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.set_driver_traffic_split(DriverTrafficSplit {
        grok: 50,
        claude: 50,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
    db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
        "claude", "sign in",
    ))
    .unwrap();
    let product = create_test_product(&db);
    let first = enroll_trial_chore(&db, &product.id, "trial live held fallback", true);
    let live = create_ready_chore_execution(&db, &first.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let second = enroll_trial_chore(&db, &product.id, "trial overflow healthy", true);
    let execution = create_ready_chore_execution(&db, &second.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_OVERFLOW);
    assert_eq!(decision.driver.as_deref(), Some("grok"));
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(snapshot["trial_arm"], serde_json::json!("treatment"));
}

#[test]
fn bedrock_opencode_trial_overflow_waits_when_every_fallback_is_blocked() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.set_driver_traffic_split(DriverTrafficSplit {
        grok: 50,
        claude: 50,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
    for driver in ["claude", "grok", "codex", "agy", "agy-3p", "kiro"] {
        db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
            driver, "sign in",
        ))
        .unwrap();
    }
    let product = create_test_product(&db);
    let first = enroll_trial_chore(&db, &product.id, "trial live all blocked", true);
    let live = create_ready_chore_execution(&db, &first.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let second = enroll_trial_chore(&db, &product.id, "trial overflow blocked", true);
    let err =
        decide_execution_driver(&db.connect().unwrap(), &second.id, ExecutionKind::ChoreImplementation).unwrap_err();
    assert!(err.downcast_ref::<DriverAllocationWait>().is_some(), "{err:#}");
}

#[test]
fn bedrock_opencode_trial_does_not_enrol_when_the_opencode_harness_is_off() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.set_metadata(boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG, "false")
        .unwrap();
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial acp off", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_ne!(decision.reason, REASON_TRIAL);
    assert_ne!(decision.driver.as_deref(), Some("bedrock"));
    if let Ok(snapshot) = db.connect().unwrap().query_row(
        "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
        [&execution.id],
        |row| row.get::<_, Option<String>>(0),
    ) {
        if let Some(raw) = snapshot {
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::json!({}));
            assert_ne!(parsed["trial_arm"], serde_json::json!("treatment"));
        }
    }
}

#[test]
fn bedrock_opencode_trial_pin_skips_enrolment() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial pin", true);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='claude' WHERE id=?1", [&chore.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_EXPLICIT);
    assert_eq!(decision.driver.as_deref(), Some("claude"));
}
