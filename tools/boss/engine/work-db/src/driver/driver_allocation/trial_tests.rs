use super::launch_tests::decision_snapshot;
use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product, open_db};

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
fn bedrock_opencode_trial_waits_for_credentials_and_recovers() {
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
    assert_eq!(decision.reason, REASON_ALLOCATION_WAIT);
    assert!(decision.driver.is_none());
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");
    let error = db.refresh_execution_driver_decision(&execution.id).unwrap_err();
    assert!(error.downcast_ref::<DriverAllocationWait>().unwrap().credentials);
    assert!(
        db.get_execution(&execution.id)
            .unwrap()
            .dispatch_wait_reason
            .unwrap()
            .contains("credentials")
    );
    assert!(format!("{error:#}").contains("bedrock"));
    let failures = db.driver_credential_failures().unwrap();
    db.clear_driver_credential_failure("bedrock", &failures["bedrock"].generation)
        .unwrap();
    let recovered = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(recovered.driver.as_deref(), Some("bedrock"));
    assert_eq!(recovered.reason, REASON_TRIAL);
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");
}

#[test]
fn bedrock_opencode_trial_waits_for_cli_admission_and_recovers() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.record_driver_cli_admission("bedrock", Some("runtime missing"))
        .unwrap();
    assert!(db.relevant_cli_admission_drivers().unwrap().contains("bedrock"));
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "trial cli hold", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_WAIT);
    assert!(decision.driver.is_none());
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");
    let error = db.refresh_execution_driver_decision(&execution.id).unwrap_err();
    assert!(format!("{error:#}").contains("runtime missing"));
    assert!(
        db.get_execution(&execution.id)
            .unwrap()
            .dispatch_wait_reason
            .unwrap()
            .contains("runtime missing")
    );
    db.record_driver_cli_admission("bedrock", None).unwrap();
    let recovered = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(recovered.driver.as_deref(), Some("bedrock"));
    assert_eq!(recovered.reason, REASON_TRIAL);
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");

    db.record_driver_cli_admission("bedrock", Some("runtime missing"))
        .unwrap();
    db.set_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, "false").unwrap();
    let released = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert!(released.driver.is_some());
    assert_ne!(released.driver.as_deref(), Some("bedrock"));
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

#[test]
fn control_refresh_adds_and_removes_trial_stamp_without_changing_driver() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "queued control", false);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let before = db.get_execution_driver_decision(&execution.id).unwrap();
    assert!(decision_snapshot(&db, &execution.id)["trial_key"].is_null());

    enable_bedrock_trial(&db);
    assert_eq!(db.refresh_execution_driver_decision(&execution.id).unwrap(), before);
    let snapshot = decision_snapshot(&db, &execution.id);
    assert_eq!(snapshot["trial_key"], BEDROCK_OPENCODE_TRIAL_5PCT_FLAG);
    assert_eq!(snapshot["trial_arm"], "control");

    db.set_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, "false").unwrap();
    assert_eq!(db.refresh_execution_driver_decision(&execution.id).unwrap(), before);
    let snapshot = decision_snapshot(&db, &execution.id);
    assert!(snapshot["trial_key"].is_null());
    assert!(snapshot["trial_arm"].is_null());
}

#[test]
fn unhosted_trial_candidate_excludes_both_arms_until_host_filter_is_disabled() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    for treatment in [false, true] {
        let chore = enroll_trial_chore(&db, &product.id, &format!("unhosted candidate {treatment}"), treatment);
        db.replace_auto_host_capabilities("local", &["drivers-probed=true".into(), "driver=claude".into()])
            .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some("claude"));
        assert!(decision_snapshot(&db, &execution.id)["trial_arm"].is_null());

        db.set_metadata("traffic_split_host_capability", "false").unwrap();
        db.refresh_execution_driver_decision(&execution.id).unwrap();
        assert_eq!(
            decision_snapshot(&db, &execution.id)["trial_arm"],
            if treatment { "treatment" } else { "control" }
        );
        db.set_metadata("traffic_split_host_capability", "true").unwrap();
    }
}

#[test]
fn treatment_overflow_uses_only_enabled_host_drivers() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    db.set_driver_traffic_split(DriverTrafficSplit::new(50, 50, 0, 0))
        .unwrap();
    let product = create_test_product(&db);
    let first = enroll_trial_chore(&db, &product.id, "hosted live", true);
    let live = create_ready_chore_execution(&db, &first.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
            [&live.id],
        )
        .unwrap();
    let second = enroll_trial_chore(&db, &product.id, "hosted overflow", true);
    db.replace_auto_host_capabilities(
        "local",
        &[
            "drivers-probed=true".into(),
            "driver=bedrock".into(),
            "driver=grok".into(),
        ],
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, &second.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_OVERFLOW);
    assert_eq!(decision.driver.as_deref(), Some("grok"));
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");
}

#[test]
fn manual_trial_queries_use_launched_families_and_the_current_schema() {
    let (_dir, db) = open_db();
    enable_bedrock_trial(&db);
    let product = create_test_product(&db);
    let chore = enroll_trial_chore(&db, &product.id, "manual readout", true);
    let execution = create_ready_chore_execution(&db, &chore.id);
    let doc = include_str!(env!("BOSS_BEDROCK_TRIAL_MANUAL_CHECKS"));
    let sql = doc.split("```sql\n").nth(1).unwrap().split("```").next().unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(sql).unwrap();
    let families = || {
        conn.query_row("SELECT COUNT(*) FROM trial_families", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(families(), 0, "allocation without a successful spawn must not count");
    conn.execute(
        "UPDATE work_executions SET model='global.amazon.ergo-1.0' WHERE id=?1",
        [&execution.id],
    )
    .unwrap();
    assert_eq!(families(), 1);
    let row = conn
        .query_row(
            "SELECT arm, reached_bedrock, has_outcome_ledger FROM trial_quality",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        ("treatment".into(), true, false),
        "missing outcome evidence stays visible"
    );
}
