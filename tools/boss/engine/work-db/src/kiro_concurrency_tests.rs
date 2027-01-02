use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_chore_manual, create_test_product, open_db,
};
use crate::{
    BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, REASON_ALLOCATION, REASON_ALLOCATION_OVERFLOW, REASON_ALLOCATION_WAIT,
    REASON_EXPLICIT, REASON_TRIAL, WorkDb, experiment_bucket,
};
use boss_engine_driver::kiro::credit_rate_limit::MESSAGE;
use boss_engine_driver::{AgentDriver, kiro::KiroDriver, opencode::OpencodeBedrockDriver};
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY, DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
    DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
};
use boss_protocol::{
    DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_KIRO, DriverTrafficSplit, KiroConcurrencyLimit,
};

fn fund(db: &WorkDb, kiro: u8, claude: u8) {
    db.set_driver_traffic_split(DriverTrafficSplit {
        kiro,
        claude,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
}

fn mark_live_kiro(db: &WorkDb, execution_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver=?1 WHERE id=?2",
            rusqlite::params![DRIVER_SLUG_KIRO, execution_id],
        )
        .unwrap();
}

fn seed_live_kiro(db: &WorkDb, product_id: &str, n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            let chore = create_test_chore(db, product_id, format!("live kiro {i}"));
            let execution = create_ready_chore_execution(db, &chore.id);
            mark_live_kiro(db, &execution.id);
            execution.id
        })
        .collect()
}

fn now() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

fn signal(db: &WorkDb, execution_id: &str, now: i64) -> KiroConcurrencyLimit {
    db.record_live_provider_refusal(DRIVER_SLUG_KIRO, execution_id, MESSAGE, now + 300, now, true)
        .unwrap();
    status(&db.connect().unwrap(), now).unwrap().unwrap()
}

fn wait_source(db: &WorkDb, execution_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [execution_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn no_signal_means_no_limit() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    seed_live_kiro(&db, &product.id, 4);
    assert!(db.kiro_concurrency_status().unwrap().is_none());
    let chore = create_test_chore(&db, &product.id, "fresh");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_KIRO));
    assert_eq!(decision.reason, REASON_ALLOCATION);
}

#[test]
fn signal_at_n_sets_limit_below_n_and_overflows() {
    let (_dir, db) = open_db();
    fund(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 4);
    let now = now();
    let status = signal(&db, &live[0], now);
    assert_eq!(status.limit, 3);
    assert_eq!(status.occupancy, 4);
    assert_eq!(db.kiro_concurrency_status().unwrap().unwrap().limit, 3);

    let mut overflowed = false;
    for i in 0..40 {
        let chore = create_test_chore(&db, &product.id, format!("overflow {i}"));
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_ne!(decision.driver.as_deref(), Some(DRIVER_SLUG_KIRO));
        if decision.reason == REASON_ALLOCATION_OVERFLOW {
            overflowed = true;
            assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
        }
    }
    assert!(
        overflowed,
        "at least one hash that would have picked Kiro must overflow"
    );
}

#[test]
fn repeated_signals_lower_the_cap_and_never_go_below_one() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 4);
    let now = now();
    assert_eq!(signal(&db, &live[0], now).limit, 3);
    assert_eq!(signal(&db, &live[1], now + 1).limit, 2);
    assert_eq!(signal(&db, &live[2], now + 2).limit, 1);
    assert_eq!(signal(&db, &live[3], now + 3).limit, 1);
}

#[test]
fn quiet_interval_steps_the_limit_up_and_then_lifts_it() {
    let (_dir, db) = open_db();
    db.set_kiro_concurrency_config(KiroConcurrencyConfig {
        quiet_interval_secs: 60,
        increase_step: 1,
        decrease_step: 1,
    })
    .unwrap();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 4);
    let conn = db.connect().unwrap();
    observe_in(&conn, &live[0], MESSAGE, 1000).unwrap();
    let first = status(&conn, 1000).unwrap().unwrap();
    assert_eq!(first.limit, 3);
    let stepped = status(&conn, 1060).unwrap().unwrap();
    assert_eq!(stepped.limit, 4);
    assert!(status(&conn, 1120).unwrap().is_none());
}

#[test]
fn at_the_limit_with_no_alternative_driver_holds() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 3);
    signal(&db, &live[0], now());
    let chore = create_test_chore(&db, &product.id, "held");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        wait_source(&db, &execution.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_KIRO_CONCURRENCY)
    );
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert!(decision.driver.is_none());
    assert_eq!(decision.reason, REASON_ALLOCATION_WAIT);
}

#[test]
fn other_drivers_are_unaffected() {
    let (_dir, db) = open_db();
    fund(&db, 0, 100);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 3);
    signal(&db, &live[0], now());
    assert!(db.kiro_concurrency_status().unwrap().is_some());
    let chore = create_test_chore(&db, &product.id, "claude work");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    assert_eq!(decision.reason, REASON_ALLOCATION);
    assert!(wait_source(&db, &execution.id).is_none());
}

#[test]
fn a_kiro_pin_holds_instead_of_overflowing() {
    let (_dir, db) = open_db();
    fund(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 3);
    signal(&db, &live[0], now());
    let chore = create_test_chore(&db, &product.id, "pinned kiro");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='kiro' WHERE id=?1", [&chore.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        wait_source(&db, &execution.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_KIRO_CONCURRENCY)
    );
}

#[test]
fn a_non_kiro_pin_is_honoured_while_kiro_is_limited() {
    let (_dir, db) = open_db();
    fund(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 3);
    signal(&db, &live[0], now());
    let chore = create_test_chore(&db, &product.id, "pinned claude");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='claude' WHERE id=?1", [&chore.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    assert_eq!(decision.reason, REASON_EXPLICIT);
    assert!(wait_source(&db, &execution.id).is_none());
}

#[test]
fn terminal_credit_rate_counts_a_finished_signaller() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 2);
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='failed' WHERE id=?1", [&live[0]])
        .unwrap();
    let status = observe_in(&db.connect().unwrap(), &live[0], MESSAGE, now()).unwrap();
    assert_eq!(status.occupancy, 2);
    assert_eq!(status.limit, 1);
}

fn credit_rate_signal(observed: i64, retry_after_ms: Option<u64>) -> boss_engine_driver::ProviderLimitSignal {
    let hint = retry_after_ms
        .map(|ms| format!(", retryAfterHintMs: {ms}"))
        .unwrap_or_default();
    let raw = format!(
        "[ACPEventAdapter] warning\nhooks.trigger.sessionEndSemanticsChanged\nHTTP 429 ThrottlingException: ClientThrottleError: Too many requests, reason: CREDIT_CONSUMPTION_RATE_EXCEEDED{hint}"
    );
    KiroDriver::default().extract_provider_limit(&raw, observed).unwrap()
}

fn plain_429_signal(observed: i64) -> boss_engine_driver::ProviderLimitSignal {
    KiroDriver::default()
        .extract_provider_limit(
            "HTTP 429 ThrottlingException: ClientThrottleError: Too many requests",
            observed,
        )
        .unwrap()
}

fn requeue(
    db: &WorkDb,
    execution_id: &str,
    signal: &boss_engine_driver::ProviderLimitSignal,
    observed: i64,
) -> crate::WorkExecution {
    db.requeue_provider_limit(
        execution_id,
        DRIVER_SLUG_KIRO,
        signal,
        observed,
        &signal.provider_message,
    )
    .unwrap()
    .successor()
    .unwrap()
}

fn not_before_source(db: &WorkDb, execution_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [execution_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn requeue_credit_rate_with_eight_live_sets_limit_to_seven() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    let observed = now();
    let signal = credit_rate_signal(observed, Some(3_600_000));
    assert!(signals_kiro_concurrency_cap(DRIVER_SLUG_KIRO, &signal));
    requeue(&db, &live[0], &signal, observed);
    let cap = db.kiro_concurrency_status().unwrap().unwrap();
    assert_eq!(cap.limit, 7);
    assert!(
        cap.last_signal.to_ascii_lowercase().contains("http 429"),
        "{}",
        cap.last_signal
    );
}

#[test]
fn requeue_plain_kiro_429_applies_the_cap() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    let observed = now();
    let signal = plain_429_signal(observed);
    assert!(signals_kiro_concurrency_cap(DRIVER_SLUG_KIRO, &signal));
    let successor = requeue(&db, &live[0], &signal, observed);
    let cap = db.kiro_concurrency_status().unwrap().unwrap();
    assert_eq!(cap.limit, 7);
    assert_eq!(cap.last_signal, signal.provider_message);
    assert_eq!(
        not_before_source(&db, &successor.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT)
    );
    assert_eq!(
        successor.dispatch_not_before.as_deref(),
        Some((observed + 60).to_string().as_str())
    );
}

#[test]
fn requeue_replay_does_not_lower_the_cap_again() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    let observed = now();
    let signal = credit_rate_signal(observed, Some(3_600_000));
    let first = requeue(&db, &live[0], &signal, observed);
    let second = db
        .requeue_provider_limit(
            &live[0],
            DRIVER_SLUG_KIRO,
            &signal,
            observed + 1,
            &signal.provider_message,
        )
        .unwrap()
        .successor()
        .unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(db.kiro_concurrency_status().unwrap().unwrap().limit, 7);
}

#[test]
fn live_refusal_then_hold_refresh_does_not_double_decrement() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    let observed = 1_700_000_000;
    db.record_live_provider_refusal(DRIVER_SLUG_KIRO, &live[0], MESSAGE, observed + 300, observed, true)
        .unwrap();
    let first = status(&db.connect().unwrap(), observed).unwrap().unwrap();
    assert_eq!(first.limit, 7);
    assert_eq!(first.last_signal, MESSAGE);
    db.record_live_provider_refusal(
        DRIVER_SLUG_KIRO,
        &live[0],
        MESSAGE,
        observed + 600,
        observed + 300,
        false,
    )
    .unwrap();
    let second = status(&db.connect().unwrap(), observed + 300).unwrap().unwrap();
    assert_eq!(second.limit, 7);
    assert_eq!(second.next_increase_epoch_s, first.next_increase_epoch_s);
    assert_eq!(second.last_signal_epoch_s, first.last_signal_epoch_s);
}

#[test]
fn lifting_the_cap_does_not_reimpose_it_from_an_active_hold() {
    let (_dir, db) = open_db();
    db.set_kiro_concurrency_config(KiroConcurrencyConfig {
        quiet_interval_secs: 60,
        increase_step: 1,
        decrease_step: 1,
    })
    .unwrap();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    db.record_live_provider_refusal(DRIVER_SLUG_KIRO, &live[0], MESSAGE, 1000 + 3600, 1000, true)
        .unwrap();
    assert_eq!(status(&db.connect().unwrap(), 1000).unwrap().unwrap().limit, 7);
    assert!(status(&db.connect().unwrap(), 1000 + 60 * 8).unwrap().is_none());
    assert!(db.list_driver_exhaustion().unwrap()[DRIVER_SLUG_KIRO].until_epoch_s > 1000 + 60 * 8);
}

#[test]
fn configured_decrease_step_is_used() {
    let (_dir, db) = open_db();
    db.set_kiro_concurrency_config(KiroConcurrencyConfig {
        quiet_interval_secs: 60,
        increase_step: 1,
        decrease_step: 2,
    })
    .unwrap();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    assert_eq!(signal(&db, &live[0], now()).limit, 6);
    assert_eq!(signal(&db, &live[1], now() + 1).limit, 4);
}

#[test]
fn partial_stored_config_fills_omitted_fields() {
    let (_dir, db) = open_db();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO metadata(key,value) VALUES (?1, ?2)",
            rusqlite::params![CONFIG_KEY, r#"{"decrease_step":2}"#],
        )
        .unwrap();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    assert_eq!(signal(&db, &live[0], now()).limit, 6);
}

#[test]
fn live_refusal_then_requeue_does_not_double_decrement() {
    let (_dir, db) = open_db();
    fund(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    let observed = now();
    db.record_live_provider_refusal(DRIVER_SLUG_KIRO, &live[0], MESSAGE, observed + 300, observed, true)
        .unwrap();
    let first = status(&db.connect().unwrap(), observed).unwrap().unwrap();
    assert_eq!(first.limit, 7);
    db.record_live_provider_refusal(
        DRIVER_SLUG_KIRO,
        &live[0],
        MESSAGE,
        observed + 600,
        observed + 300,
        false,
    )
    .unwrap();
    let signal = credit_rate_signal(observed + 300, Some(3_600_000));
    match db
        .requeue_provider_limit_already_observed(
            &live[0],
            DRIVER_SLUG_KIRO,
            &signal,
            observed + 300,
            &signal.provider_message,
        )
        .unwrap()
    {
        crate::ProviderLimitRequeue::Requeued(_) => {}
        other => panic!("expected successor, got {other:?}"),
    }
    let second = status(&db.connect().unwrap(), observed + 300).unwrap().unwrap();
    assert_eq!(second.limit, 7);
    assert_eq!(second.last_signal_epoch_s, first.last_signal_epoch_s);
    assert_eq!(second.next_increase_epoch_s, first.next_increase_epoch_s);
}

fn pin_kiro(db: &WorkDb, execution_id: &str) {
    let work_item_id = db.get_execution(execution_id).unwrap().work_item_id;
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='kiro' WHERE id=?1", [&work_item_id])
        .unwrap();
}

#[test]
fn pinned_successor_keeps_provider_deadline_when_kiro_is_at_cap() {
    let (_dir, db) = open_db();
    fund(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    pin_kiro(&db, &live[0]);
    let observed = now();
    let signal = credit_rate_signal(observed, Some(3_600_000));
    let successor = requeue(&db, &live[0], &signal, observed);
    let deadline = (observed + 3600).to_string();
    assert_eq!(successor.dispatch_not_before.as_deref(), Some(deadline.as_str()));
    assert_eq!(
        not_before_source(&db, &successor.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT)
    );
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&live[1]])
        .unwrap();
    db.refresh_execution_driver_decision(&successor.id).unwrap();
    let after = db.get_execution(&successor.id).unwrap();
    assert_eq!(after.dispatch_not_before.as_deref(), Some(deadline.as_str()));
    assert_eq!(
        not_before_source(&db, &successor.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT)
    );
}

#[test]
fn overflowed_successor_does_not_wait_out_the_kiro_retry() {
    let (_dir, db) = open_db();
    fund(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_kiro(&db, &product.id, 8);
    let observed = now();
    let signal = credit_rate_signal(observed, Some(3_600_000));
    let successor = requeue(&db, &live[0], &signal, observed);
    let decision = db.get_execution_driver_decision(&successor.id).unwrap().unwrap();
    assert_ne!(decision.driver.as_deref(), Some(DRIVER_SLUG_KIRO));
    assert!(db.get_execution(&successor.id).unwrap().dispatch_not_before.is_none());
    assert!(not_before_source(&db, &successor.id).is_none());
}

fn fund_bedrock(db: &WorkDb, bedrock: u8, claude: u8) {
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock,
        claude,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
}

fn mark_live_bedrock(db: &WorkDb, execution_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver=?1 WHERE id=?2",
            rusqlite::params![DRIVER_SLUG_BEDROCK, execution_id],
        )
        .unwrap();
}

fn seed_live_bedrock(db: &WorkDb, product_id: &str, n: usize) -> Vec<String> {
    static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    (0..n)
        .map(|_| {
            let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let chore = create_test_chore(db, product_id, format!("live bedrock {seq}"));
            let execution = create_ready_chore_execution(db, &chore.id);
            mark_live_bedrock(db, &execution.id);
            execution.id
        })
        .collect()
}

fn bedrock_429_signal(observed: i64) -> boss_engine_driver::ProviderLimitSignal {
    OpencodeBedrockDriver::default()
        .extract_provider_limit(
            "AI_RetryError: ThrottlingException: Too many requests, please wait before trying again.",
            observed,
        )
        .expect("opencode Bedrock driver extracts 429 rate-limit signal")
}

#[test]
fn bedrock_defaults_to_a_one_worker_hard_cap_and_overflows_unpinned_work() {
    let (_dir, db) = open_db();
    let initial = db.bedrock_concurrency_status().unwrap();
    assert_eq!(initial.limit, 1);
    assert_eq!(initial.min_limit, 1);
    assert_eq!(initial.max_limit, 2);
    assert_eq!(initial.occupancy, 0);
    assert!(initial.adaptive_enabled);

    fund_bedrock(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_bedrock(&db, &product.id, 1);
    assert_eq!(db.bedrock_concurrency_status().unwrap().occupancy, 1);

    let mut overflowed_exec = None;
    for i in 0..40 {
        let chore = create_test_chore(&db, &product.id, format!("bedrock overflow {i}"));
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_ne!(decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
        if decision.reason == REASON_ALLOCATION_OVERFLOW {
            assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
            overflowed_exec = Some(execution.id);
        }
    }
    let overflow_id = overflowed_exec.expect("at least one hash that would have picked Bedrock must overflow");
    let raw_split: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
            [&overflow_id],
            |r| r.get(0),
        )
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw_split).unwrap();
    assert_eq!(parsed["bedrock_overflow"], serde_json::json!(true));
    assert_eq!(parsed["overflow_from"], serde_json::json!(DRIVER_SLUG_BEDROCK));
    assert!(parsed.get("kiro_overflow").is_none());

    // The active Bedrock execution excludes itself when revalidated before launch.
    let self_decision = db.refresh_execution_driver_decision(&live[0]).unwrap().unwrap();
    assert!(self_decision.driver.is_some());
}

#[test]
fn trial_treatment_overflows_the_one_worker_bedrock_cap() {
    let (_dir, db) = open_db();
    seed_live_bedrock(&db, &create_test_product(&db).id, 1);
    db.set_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, "true").unwrap();
    let product = create_test_product(&db);
    let mut overflowed = None;
    for i in 0..400 {
        let chore = create_test_chore_manual(&db, &product.id, format!("trial overflow {i}"));
        let buckets = boss_feature_flags::route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
            .expect("production trial is collected")
            .treatment_buckets;
        if experiment_bucket(&chore.id, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG) >= buckets {
            continue;
        }
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_ne!(decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
        if decision.reason == REASON_ALLOCATION_OVERFLOW {
            assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
            let raw: String = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
                    [&execution.id],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["trial_arm"], serde_json::json!("treatment"));
            overflowed = Some(execution.id);
            break;
        }
        assert_ne!(
            decision.reason, REASON_TRIAL,
            "a treatment family at cap must overflow rather than wait"
        );
    }
    overflowed.expect("a treatment family must overflow the 1-worker Bedrock cap");
}

#[test]
fn bedrock_explicit_pin_holds_at_cap_and_admits_when_slot_frees() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_bedrock(&db, &product.id, 1);

    let chore = create_test_chore(&db, &product.id, "pinned bedrock");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        wait_source(&db, &execution.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY)
    );
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert!(decision.driver.is_none());
    assert_eq!(decision.reason, REASON_ALLOCATION_WAIT);

    // Once the running Bedrock worker finishes, the pinned row is admitted.
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&live[0]])
        .unwrap();
    let admitted = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(admitted.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
    assert_eq!(admitted.reason, REASON_EXPLICIT);
    assert!(wait_source(&db, &execution.id).is_none());
}

#[test]
fn bedrock_at_cap_with_no_alternative_driver_holds() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 100, 0);
    let product = create_test_product(&db);
    seed_live_bedrock(&db, &product.id, 1);

    let chore = create_test_chore(&db, &product.id, "bedrock only held");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        wait_source(&db, &execution.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY)
    );
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert!(decision.driver.is_none());
    assert_eq!(decision.reason, REASON_ALLOCATION_WAIT);
}

#[test]
fn overflow_skips_other_capped_drivers_when_kiro_and_bedrock_are_both_full() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit {
        kiro: 40,
        bedrock: 40,
        claude: 20,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
    let product = create_test_product(&db);
    let kiro_live = seed_live_kiro(&db, &product.id, 1);
    signal(&db, &kiro_live[0], now());
    seed_live_bedrock(&db, &product.id, 1);

    let mut overflowed = 0;
    for i in 0..30 {
        let chore = create_test_chore(&db, &product.id, format!("both capped {i}"));
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
        if decision.reason == REASON_ALLOCATION_OVERFLOW {
            overflowed += 1;
        }
    }
    assert!(overflowed > 0);
}

#[test]
fn bedrock_never_steps_up_from_idle_silence_or_under_saturated_occupancy() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        max_limit: 3,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();

    // 24 hours of idle wall-clock silence does not step up.
    let idle = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(0)
                .active_ms(86_400_000)
                .admitted_requests(500)
                .build(),
            now() + 86_400,
        )
        .unwrap();
    assert!(!idle.limit_changed);
    assert_eq!(idle.status.limit, 1);
    assert_eq!(idle.status.probe_active_secs, 0);

    // At limit = 2, running only 1 worker (occupancy < limit) does not probe upward.
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        initial_limit: 2,
        max_limit: 4,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute("DELETE FROM metadata WHERE key=?1", [BEDROCK_STATE_KEY])
        .unwrap();
    assert_eq!(db.bedrock_concurrency_status().unwrap().limit, 2);
    let under = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(2_400_000)
                .admitted_requests(250)
                .build(),
            now(),
        )
        .unwrap();
    assert!(!under.limit_changed);
    assert_eq!(under.status.limit, 2);
    assert_eq!(under.status.probe_active_secs, 0);
}

#[test]
fn bedrock_steps_up_only_after_30_active_minutes_100_admitted_and_under_15_percent_429() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        max_limit: 3,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    let t = now();

    // 29 active minutes with 120 admitted requests: still below the 30-minute gate.
    let partial = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(29 * 60 * 1000)
                .admitted_requests(120)
                .throttled_attempts(0)
                .build(),
            t,
        )
        .unwrap();
    assert!(!partial.limit_changed);
    assert_eq!(partial.status.limit, 1);
    assert_eq!(partial.status.probe_active_secs, 29 * 60);

    // Final active minute crosses 1,800s with 0% 429s -> steps up 1 -> 2.
    let stepped = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(60 * 1000)
                .admitted_requests(0)
                .throttled_attempts(0)
                .build(),
            t + 60,
        )
        .unwrap();
    assert!(stepped.limit_changed);
    assert_eq!(stepped.status.limit, 2);
    assert_eq!(stepped.status.probe_active_secs, 0);
    assert_eq!(stepped.status.probe_admitted_requests, 0);

    // At limit = 2: 30 active minutes with only 99 admitted requests stays at 2.
    let short_requests = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(2)
                .active_ms(30 * 60 * 1000)
                .admitted_requests(99)
                .throttled_attempts(0)
                .build(),
            t + 2_000,
        )
        .unwrap();
    assert!(!short_requests.limit_changed);
    assert_eq!(short_requests.status.limit, 2);

    // 1 more admitted request completes 100 admitted -> steps up 2 -> 3 (max_limit).
    let to_max = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(2)
                .active_ms(0)
                .admitted_requests(1)
                .throttled_attempts(0)
                .build(),
            t + 2_005,
        )
        .unwrap();
    assert!(to_max.limit_changed);
    assert_eq!(to_max.status.limit, 3);
}

#[test]
fn bedrock_does_not_step_up_at_or_above_15_percent_429_and_recovers_on_next_clean_window() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        max_limit: 3,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    let t = now();

    // Exactly 15.00% (30 / 200) is NOT strictly < 15%: stays at 1 and resets probe window.
    let at_fifteen = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(30 * 60 * 1000)
                .admitted_requests(170)
                .throttled_attempts(30)
                .build(),
            t,
        )
        .unwrap();
    assert!(!at_fifteen.limit_changed);
    assert_eq!(at_fifteen.status.limit, 1);
    assert_eq!(at_fifteen.status.probe_active_secs, 0);

    // Just over 15% (31 / 200 = 15.5%): stays at 1 and resets probe window.
    let over_fifteen = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(30 * 60 * 1000)
                .admitted_requests(169)
                .throttled_attempts(31)
                .build(),
            t + 2_000,
        )
        .unwrap();
    assert!(!over_fifteen.limit_changed);
    assert_eq!(over_fifteen.status.limit, 1);
    assert_eq!(over_fifteen.status.probe_active_secs, 0);

    // Just under 15% (29 / 200 = 14.5% < 15%) qualifies and steps up 1 -> 2.
    let under_fifteen = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(30 * 60 * 1000)
                .admitted_requests(171)
                .throttled_attempts(29)
                .build(),
            t + 4_000,
        )
        .unwrap();
    assert!(under_fifteen.limit_changed);
    assert_eq!(under_fifteen.status.limit, 2);
}

#[test]
fn migrate_bedrock_step_up_max_throttled_updates_old_default_and_preserves_custom_and_progress() {
    // Install with the former 500 bps default stored moves to 1500 bps and keeps
    // other config fields and current window progress intact.
    let (_dir, db) = open_db();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                BEDROCK_CONFIG_KEY,
                r#"{"min_limit":1,"initial_limit":1,"max_limit":4,"step_up_max_throttled_bps":500}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                BEDROCK_STATE_KEY,
                r#"{"limit":1,"probe_active_ms":900000,"probe_admitted_requests":55,"probe_throttled_attempts":6}"#
            ],
        )
        .unwrap();
        migrate_bedrock_step_up_max_throttled_bps(&conn).unwrap();
        let config = load_bedrock_config(&conn).unwrap();
        assert_eq!(config.step_up_max_throttled_bps, 1500);
        assert_eq!(config.max_limit, 4);
        let state = load_bedrock_state(&conn, &config).unwrap();
        assert_eq!(state.probe.probe_active_ms, 900_000);
        assert_eq!(state.probe.probe_admitted_requests, 55);
        assert_eq!(state.probe.probe_throttled_attempts, 6);
    }

    // Install with a custom value keeps that value untouched.
    let (_dir, db) = open_db();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                BEDROCK_CONFIG_KEY,
                r#"{"min_limit":1,"initial_limit":1,"max_limit":3,"step_up_max_throttled_bps":800}"#
            ],
        )
        .unwrap();
        migrate_bedrock_step_up_max_throttled_bps(&conn).unwrap();
        let config = load_bedrock_config(&conn).unwrap();
        assert_eq!(config.step_up_max_throttled_bps, 800);
        assert_eq!(config.max_limit, 3);
    }

    // Install with only max_limit stored stays minimal and uses the new 1500 bps default.
    let (_dir, db) = open_db();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![BEDROCK_CONFIG_KEY, r#"{"max_limit":3}"#],
        )
        .unwrap();
        migrate_bedrock_step_up_max_throttled_bps(&conn).unwrap();
        let raw: String = conn
            .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_CONFIG_KEY], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(raw, r#"{"max_limit":3}"#);
        let config = load_bedrock_config(&conn).unwrap();
        assert_eq!(config.step_up_max_throttled_bps, 1500);
        assert_eq!(config.max_limit, 3);
    }
}

#[test]
fn bedrock_storm_steps_down_and_clears_probe_progress() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        initial_limit: 3,
        max_limit: 4,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    let product = create_test_product(&db);
    seed_live_bedrock(&db, &product.id, 3);
    let t = now();

    // Accrue 15 active minutes of probe progress at occupancy 3.
    let probing = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(3)
                .active_ms(15 * 60 * 1000)
                .admitted_requests(80)
                .build(),
            t,
        )
        .unwrap();
    assert_eq!(probing.status.limit, 3);
    assert_eq!(probing.status.probe_active_secs, 15 * 60);

    // Storm opens -> steps down 3 -> 2, clears probe progress, records evidence.
    let storm = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(3)
                .storm_active(true)
                .storm_evidence("a request hit 5 consecutive HTTP 429s (x-amzn-requestid req-storm)")
                .build(),
            t + 10,
        )
        .unwrap();
    assert!(storm.limit_changed);
    assert_eq!(storm.status.limit, 2);
    assert_eq!(storm.status.probe_active_secs, 0);
    assert_eq!(storm.status.probe_admitted_requests, 0);
    assert_eq!(storm.status.last_signal_epoch_s, Some(t + 10));
    assert!(
        storm
            .status
            .last_signal
            .as_deref()
            .unwrap()
            .contains("5 consecutive HTTP 429s")
    );

    // Ongoing storm without a new storm opening does not double-decrement.
    let ongoing = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(2)
                .active_ms(30_000)
                .admitted_requests(10)
                .storm_active(true)
                .build(),
            t + 40,
        )
        .unwrap();
    assert!(!ongoing.limit_changed);
    assert_eq!(ongoing.status.limit, 2);
    assert_eq!(ongoing.status.probe_active_secs, 0);
}

#[test]
fn bedrock_terminal_429_requeue_steps_down_cools_down_90s_and_overflows_unpinned() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        initial_limit: 2,
        max_limit: 3,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    fund_bedrock(&db, 50, 50);
    let product = create_test_product(&db);
    let live = seed_live_bedrock(&db, &product.id, 2);
    let pinned_work = db.get_execution(&live[0]).unwrap().work_item_id;
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&pinned_work])
        .unwrap();

    let observed = now();
    let signal = bedrock_429_signal(observed);
    let pinned_successor = db
        .requeue_provider_limit(
            &live[0],
            DRIVER_SLUG_BEDROCK,
            &signal,
            observed,
            &signal.provider_message,
        )
        .unwrap()
        .successor()
        .unwrap();
    let status = db.bedrock_concurrency_status().unwrap();
    assert_eq!(status.limit, 1);
    assert_eq!(status.last_signal_epoch_s, Some(observed));
    assert!(!db.list_driver_exhaustion().unwrap().contains_key(DRIVER_SLUG_BEDROCK));
    assert_eq!(
        pinned_successor.dispatch_not_before.as_deref(),
        Some(
            (observed + DEFAULT_BEDROCK_RATE_LIMIT_COOLDOWN_SECS)
                .to_string()
                .as_str()
        )
    );
    assert_eq!(
        not_before_source(&db, &pinned_successor.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT)
    );

    // Replaying the same requeue is idempotent.
    let replayed = db
        .requeue_provider_limit(
            &live[0],
            DRIVER_SLUG_BEDROCK,
            &signal,
            observed + 5,
            &signal.provider_message,
        )
        .unwrap()
        .successor()
        .unwrap();
    assert_eq!(replayed.id, pinned_successor.id);

    // Unpinned Bedrock terminal 429 overflows onto Claude and clears Bedrock's cooldown.
    let extra = seed_live_bedrock(&db, &product.id, 1);
    let unpinned_successor = db
        .requeue_provider_limit(
            &live[1],
            DRIVER_SLUG_BEDROCK,
            &signal,
            observed + 10,
            &signal.provider_message,
        )
        .unwrap()
        .successor()
        .unwrap();
    let decision = db
        .get_execution_driver_decision(&unpinned_successor.id)
        .unwrap()
        .unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    assert!(
        db.get_execution(&unpinned_successor.id)
            .unwrap()
            .dispatch_not_before
            .is_none()
    );
    assert!(not_before_source(&db, &unpinned_successor.id).is_none());
    let _ = extra;
}

#[test]
fn bedrock_adaptive_concurrency_kill_switch_pins_to_static_one_and_gates_transitions() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        initial_limit: 3,
        max_limit: 4,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    assert_eq!(db.bedrock_concurrency_status().unwrap().limit, 3);

    // Disabling the kill switch falls back to a static 1-worker cap (never unlimited).
    db.set_bedrock_adaptive_concurrency(false).unwrap();
    let disabled = db.bedrock_concurrency_status().unwrap();
    assert_eq!(disabled.limit, 1);
    assert!(!disabled.adaptive_enabled);

    // Enforcement pins Bedrock to 1 concurrent worker even though configured max_limit is 4.
    fund_bedrock(&db, 100, 0);
    let product = create_test_product(&db);
    seed_live_bedrock(&db, &product.id, 1);
    let chore = create_test_chore(&db, &product.id, "held under static cap");
    let execution = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        wait_source(&db, &execution.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY)
    );

    // Adaptive transitions (both step-up and step-down) are gated off while disabled.
    let probe = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(30 * 60 * 1000)
                .admitted_requests(200)
                .build(),
            now(),
        )
        .unwrap();
    assert!(!probe.limit_changed);
    assert_eq!(probe.status.limit, 1);

    let storm = db
        .observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .storm_active(true)
                .storm_evidence("storm while disabled")
                .build(),
            now() + 10,
        )
        .unwrap();
    assert!(!storm.limit_changed);
    assert_eq!(storm.status.limit, 1);
    assert!(storm.status.last_signal.is_none());

    // Re-enabling restores the adaptive limit (3) and wakes the held Bedrock execution.
    db.set_bedrock_adaptive_concurrency(true).unwrap();
    let restored = db.bedrock_concurrency_status().unwrap();
    assert_eq!(restored.limit, 3);
    assert!(restored.adaptive_enabled);
    assert!(wait_source(&db, &execution.id).is_none());
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
}

#[test]
fn bedrock_concurrency_cap_switch_removes_enforcement_and_provider_limit_handling() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 100, 0);
    let product = create_test_product(&db);
    seed_live_bedrock(&db, &product.id, 1);
    let signal = bedrock_429_signal(now());
    let at_limit = || at_limit_for_driver(&db.connect().unwrap(), DRIVER_SLUG_BEDROCK, None, now()).unwrap();

    assert!(at_limit());
    assert!(!db.provider_limit_suppressed(DRIVER_SLUG_BEDROCK, &signal).unwrap());

    db.set_bedrock_concurrency_cap(false).unwrap();
    assert!(!at_limit());
    assert!(db.provider_limit_suppressed(DRIVER_SLUG_BEDROCK, &signal).unwrap());
    assert!(!db.provider_limit_suppressed(DRIVER_SLUG_KIRO, &signal).unwrap());

    db.set_bedrock_concurrency_cap(true).unwrap();
    assert!(at_limit());
    assert!(!db.provider_limit_suppressed(DRIVER_SLUG_BEDROCK, &signal).unwrap());
}

#[test]
fn repeated_bedrock_terminal_429s_without_an_alternative_exhaust_budget_and_raise_attention() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 100, 0);
    let product = create_test_product(&db);
    let mut current = seed_live_bedrock(&db, &product.id, 1).remove(0);
    let work_item = db.get_execution(&current).unwrap().work_item_id;
    let observed = now();
    let signal = bedrock_429_signal(observed);
    for attempt in 1..=3 {
        let next = db
            .requeue_provider_limit(&current, DRIVER_SLUG_BEDROCK, &signal, observed, "terminal 429")
            .unwrap()
            .successor()
            .unwrap();
        assert_eq!(next.transient_failure_count, attempt);
        let replay = db
            .requeue_provider_limit(&current, DRIVER_SLUG_BEDROCK, &signal, observed, "terminal 429")
            .unwrap()
            .successor()
            .unwrap();
        assert_eq!(replay.id, next.id);
        assert_eq!(replay.transient_failure_count, attempt);
        current = next.id;
    }
    assert!(matches!(
        db.requeue_provider_limit(&current, DRIVER_SLUG_BEDROCK, &signal, observed, "terminal 429")
            .unwrap(),
        crate::ProviderLimitRequeue::RetryBudgetExhausted
    ));
    assert_eq!(db.get_execution(&current).unwrap().status, ExecutionStatus::Failed);
    assert!(
        db.list_executions(Some(&work_item))
            .unwrap()
            .iter()
            .all(|e| e.status.is_terminal())
    );
    assert!(
        db.list_attention_items_for_work_item(&work_item)
            .unwrap()
            .iter()
            .any(|a| a.kind == ATTENTION_KIND_RECOVERY_EXHAUSTED)
    );
    assert!(matches!(
        db.requeue_provider_limit(&current, DRIVER_SLUG_BEDROCK, &signal, observed, "duplicate 429")
            .unwrap(),
        crate::ProviderLimitRequeue::AlreadySettled
    ));
}

#[test]
fn routing_snapshot_carries_the_bedrock_cap_occupancy_and_last_signal() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        initial_limit: 3,
        max_limit: 4,
        ..BedrockConcurrencyConfig::default()
    })
    .unwrap();
    fund_bedrock(&db, 100, 0);
    let bedrock = || db.driver_availability().unwrap().routing().bedrock_concurrency;

    let idle = bedrock().unwrap();
    assert_eq!((idle.limit, idle.max_limit, idle.occupancy), (3, 4, 0));
    assert!(idle.adaptive_enabled);
    assert!(idle.last_signal_epoch_s.is_none() && idle.last_signal.is_none());
    assert!(!idle.at_limit());

    let product = create_test_product(&db);
    seed_live_bedrock(&db, &product.id, 3);
    assert!(bedrock().unwrap().at_limit());

    db.observe_bedrock_throttle(
        &BedrockActivitySample::builder()
            .active_occupancy(3)
            .storm_active(true)
            .storm_evidence("6 of 8 requests throttled")
            .build(),
        1_000,
    )
    .unwrap();
    let stepped_down = bedrock().unwrap();
    assert_eq!((stepped_down.limit, stepped_down.occupancy), (2, 3));
    assert_eq!(stepped_down.last_signal_epoch_s, Some(1_000));
    assert_eq!(stepped_down.last_signal.as_deref(), Some("6 of 8 requests throttled"));

    db.set_bedrock_concurrency_cap(false).unwrap();
    assert!(bedrock().is_none());
}

fn clean_full_window(db: &WorkDb, occupancy: u32, at: i64) -> BedrockThrottleUpdate {
    db.observe_bedrock_throttle(
        &BedrockActivitySample::builder()
            .active_occupancy(occupancy)
            .active_ms(30 * 60 * 1000)
            .admitted_requests(100)
            .build(),
        at,
    )
    .unwrap()
}

fn stored_bedrock_config(db: &WorkDb) -> serde_json::Value {
    let raw: String = db
        .connect()
        .unwrap()
        .query_row("SELECT value FROM metadata WHERE key=?1", [BEDROCK_CONFIG_KEY], |r| {
            r.get(0)
        })
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn a_chosen_bedrock_maximum_is_the_only_thing_stored_and_survives_a_restart() {
    let (dir, db) = open_db();
    assert_eq!(db.set_bedrock_max_workers(1).unwrap(), 2, "never chosen reads as 2");
    // Thresholds nobody chose are not written, so they keep following the defaults.
    assert_eq!(stored_bedrock_config(&db), serde_json::json!({"max_limit": 1}));
    drop(db);

    let reopened = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    assert_eq!(reopened.bedrock_concurrency_status().unwrap().max_limit, 1);
    let setting = reopened.driver_availability().unwrap().routing().bedrock_max_workers;
    assert_eq!(
        setting,
        Some(boss_protocol::BedrockMaxWorkersSetting {
            max_workers: 1,
            upper_bound: BEDROCK_MAX_WORKERS_UPPER_BOUND,
            cap_enabled: true,
        })
    );
}

#[test]
fn setting_the_bedrock_maximum_keeps_other_stored_thresholds() {
    let (_dir, db) = open_db();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO metadata(key,value) VALUES (?1, ?2)",
            rusqlite::params![BEDROCK_CONFIG_KEY, r#"{"step_up_min_admitted_requests":7}"#],
        )
        .unwrap();
    db.set_bedrock_max_workers(3).unwrap();
    assert_eq!(
        stored_bedrock_config(&db),
        serde_json::json!({"step_up_min_admitted_requests": 7, "max_limit": 3})
    );
}

#[test]
fn bedrock_maximum_outside_its_bounds_is_refused_and_not_stored() {
    let (_dir, db) = open_db();
    db.set_bedrock_max_workers(1).unwrap();
    db.set_bedrock_max_workers(BEDROCK_MAX_WORKERS_UPPER_BOUND).unwrap();
    for refused in [0, BEDROCK_MAX_WORKERS_UPPER_BOUND + 1] {
        let error = db.set_bedrock_max_workers(refused).unwrap_err().to_string();
        assert!(error.contains("must be between 1 and 8"), "{error}");
    }
    assert_eq!(
        db.bedrock_concurrency_status().unwrap().max_limit,
        BEDROCK_MAX_WORKERS_UPPER_BOUND
    );
}

#[test]
fn bedrock_default_maximum_lets_the_live_limit_step_from_one_to_two_and_no_further() {
    let (_dir, db) = open_db();
    let t = now();
    let stepped = clean_full_window(&db, 1, t);
    assert!(stepped.limit_changed);
    assert_eq!(stepped.status.limit, 2);
    let at_max = clean_full_window(&db, 2, t + 2_000);
    assert!(!at_max.limit_changed);
    assert_eq!(at_max.status.limit, 2);
}

#[test]
fn raising_the_bedrock_maximum_does_not_skip_the_step_up_rule() {
    let (_dir, db) = open_db();
    let t = now();
    clean_full_window(&db, 1, t);
    db.set_bedrock_max_workers(5).unwrap();
    let raised = db.bedrock_concurrency_status().unwrap();
    assert_eq!((raised.limit, raised.max_limit), (2, 5));
    assert_eq!(clean_full_window(&db, 2, t + 2_000).status.limit, 3);
}

#[test]
fn progress_made_at_the_maximum_is_kept_when_the_maximum_is_raised() {
    let (_dir, db) = open_db();
    db.set_bedrock_max_workers(1).unwrap();
    let t = now();
    let observe = |active_minutes: u64, admitted: u64, at: i64| {
        db.observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(active_minutes * 60 * 1000)
                .admitted_requests(admitted)
                .build(),
            at,
        )
        .unwrap()
    };
    // A window completed at the maximum is spent there, not saved up.
    let spent = observe(30, 100, t);
    assert_eq!((spent.status.limit, spent.status.probe_admitted_requests), (1, 0));
    observe(20, 60, t + 1_200);

    db.set_bedrock_max_workers(2).unwrap();
    let raised = db.bedrock_concurrency_status().unwrap();
    assert_eq!((raised.limit, raised.probe_admitted_requests), (1, 60));
    assert_eq!(observe(10, 39, t + 1_800).status.limit, 1);
    assert_eq!(observe(0, 1, t + 1_801).status.limit, 2);
}

#[test]
fn a_window_that_does_not_raise_the_limit_is_explained_in_the_log() {
    let log = crate::test_support::log_capture::install();
    let (_dir, db) = open_db();
    let complete_window = |admitted: u64, throttled: u64| {
        db.observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(30 * 60 * 1000)
                .admitted_requests(admitted)
                .throttled_attempts(throttled)
                .build(),
            now(),
        )
        .unwrap()
    };
    // Counts no other test uses, because the captured log is shared.
    assert!(!complete_window(191, 37).limit_changed);
    db.set_bedrock_max_workers(1).unwrap();
    assert!(!complete_window(193, 2).limit_changed);
    let log = String::from_utf8_lossy(&log.lock()).into_owned();
    let line = |counts: &str| log.lines().find(|line| line.contains(counts)).unwrap().to_owned();
    let noisy = line("admitted_requests=191 throttled_attempts=37 throttled_percent=16.2");
    assert!(noisy.contains("INFO"), "{noisy}");
    assert!(noisy.contains("required_below_percent=15.0"), "{noisy}");
    assert!(noisy.contains("too many requests throttled"), "{noisy}");
    let at_maximum = line("admitted_requests=193 throttled_attempts=2 throttled_percent=1.0");
    assert!(at_maximum.contains("already at the maximum"), "{at_maximum}");
}

#[test]
fn the_resume_point_is_stored_even_for_samples_that_earn_no_progress() {
    let (dir, db) = open_db();
    assert_eq!(db.bedrock_counted_through_ms().unwrap(), None);
    let observe = |sample: BedrockActivitySample| db.observe_bedrock_throttle(&sample, now()).unwrap();
    // Two workers while the limit is one: not a probe of the current limit.
    let mismatched = observe(
        BedrockActivitySample::builder()
            .active_occupancy(2)
            .admitted_requests(5)
            .counted_through_ms(1_000)
            .build(),
    );
    assert_eq!(mismatched.status.probe_admitted_requests, 0);
    assert_eq!(db.bedrock_counted_through_ms().unwrap(), Some(1_000));
    observe(
        BedrockActivitySample::builder()
            .active_occupancy(1)
            .storm_active(true)
            .storm_evidence("a request hit 5 consecutive HTTP 429s")
            .counted_through_ms(2_000)
            .build(),
    );
    clean_full_window(&db, 1, now());
    drop(db);
    let reopened = WorkDb::open(dir.path().join("state.db")).unwrap();
    assert_eq!(reopened.bedrock_counted_through_ms().unwrap(), Some(2_000));
}

#[test]
fn lowering_the_bedrock_maximum_stops_no_worker_and_only_holds_admissions() {
    let (_dir, db) = open_db();
    db.set_bedrock_max_workers(3).unwrap();
    let t = now();
    clean_full_window(&db, 1, t);
    assert_eq!(clean_full_window(&db, 2, t + 2_000).status.limit, 3);
    fund_bedrock(&db, 100, 0);
    let product = create_test_product(&db);
    let live = seed_live_bedrock(&db, &product.id, 3);

    db.set_bedrock_max_workers(1).unwrap();
    let lowered = db.bedrock_concurrency_status().unwrap();
    assert_eq!((lowered.limit, lowered.occupancy), (1, 3));
    for execution_id in &live {
        assert_eq!(db.get_execution(execution_id).unwrap().status, ExecutionStatus::Running);
    }
    let chore = create_test_chore(&db, &product.id, "held after lowering");
    let held = create_ready_chore_execution(&db, &chore.id);
    assert_eq!(
        wait_source(&db, &held.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY)
    );

    // Raising it again restores only the permission to probe, not the old limit.
    db.set_bedrock_max_workers(3).unwrap();
    assert_eq!(db.bedrock_concurrency_status().unwrap().limit, 1);
    assert_eq!(
        wait_source(&db, &held.id).as_deref(),
        Some(DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY)
    );
}

#[test]
fn each_bedrock_kill_switch_overrides_a_chosen_maximum() {
    let (_dir, db) = open_db();
    db.set_bedrock_max_workers(4).unwrap();
    clean_full_window(&db, 1, now());
    let setting = || db.driver_availability().unwrap().routing().bedrock_max_workers.unwrap();

    db.set_bedrock_adaptive_concurrency(false).unwrap();
    let pinned = db.bedrock_concurrency_status().unwrap();
    assert_eq!((pinned.limit, pinned.max_limit), (1, 4));
    assert!(setting().cap_enabled);

    db.set_bedrock_concurrency_cap(false).unwrap();
    assert!(!setting().cap_enabled);
    assert_eq!(setting().max_workers, 4);
    assert!(
        db.driver_availability()
            .unwrap()
            .routing()
            .bedrock_concurrency
            .is_none()
    );
    // The maximum stays settable while nothing enforces it.
    db.set_bedrock_max_workers(3).unwrap();
    assert_eq!(setting().max_workers, 3);
}

#[test]
fn bedrock_429s_across_successors_move_the_work_at_ten_minutes_without_spending_a_retry() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 99, 1);
    let product = create_test_product(&db);
    let first = seed_stall_bedrock(&db, &product.id, "task_bedrock_stall_15", DRIVER_SLUG_BEDROCK);
    let start = now();
    let refuse = |execution: &str, at: i64| {
        db.requeue_provider_limit(
            execution,
            DRIVER_SLUG_BEDROCK,
            &bedrock_429_signal(at),
            at,
            "terminal 429",
        )
        .unwrap()
        .successor()
        .unwrap()
    };

    // Even a budget already spent on earlier failures must reach the move.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET transient_failure_count = 3 WHERE id = ?1",
            [&first],
        )
        .unwrap();
    let mut previous = first;
    for offset in [0, 90, 180, 270, 599] {
        let successor = refuse(&previous, start + offset);
        assert_eq!(
            successor.transient_failure_count, 3,
            "waiting for a move is not a retry"
        );
        assert_eq!(successor.status, ExecutionStatus::Ready);
        let until: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT dispatch_not_before FROM work_executions WHERE id = ?1",
                [&successor.id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(until.parse::<i64>().unwrap() >= start + 600);
        previous = successor.id;
    }
    let moved = refuse(&previous, start + 600);
    assert_eq!(moved.transient_failure_count, 3, "a move is not a retry");

    let routing = crate::driver_allocation::decide_execution_driver_for_probe(
        &db.connect().unwrap(),
        &moved.work_item_id,
        moved.kind,
        None,
    )
    .unwrap();
    assert_eq!(routing.decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
}

// Fixed work ids cover both sides of the 99% Bedrock / 1% Claude split.
// Assert the actual allocation before forcing the historical Bedrock run.
fn seed_stall_bedrock(db: &WorkDb, product_id: &str, work_id: &str, allocated: &str) -> String {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
             VALUES (?1, ?2, 'chore', 'Bedrock stall', 'active', '1', '1')",
            rusqlite::params![work_id, product_id],
        )
        .unwrap();
    let execution = create_ready_chore_execution(db, work_id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(allocated));
    assert_eq!(decision.reason, REASON_ALLOCATION);
    mark_live_bedrock(db, &execution.id);
    execution.id
}

#[test]
fn bedrock_429_clears_the_retry_wait_when_the_successor_allocates_to_claude() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 99, 1);
    let product = create_test_product(&db);
    let first = seed_stall_bedrock(&db, &product.id, "task_bedrock_stall_19", DRIVER_SLUG_CLAUDE);
    let at = now();
    let successor = db
        .requeue_provider_limit(&first, DRIVER_SLUG_BEDROCK, &bedrock_429_signal(at), at, "terminal 429")
        .unwrap()
        .successor()
        .unwrap();
    let decision = db.get_execution_driver_decision(&successor.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE));
    let stored = db.get_execution(&successor.id).unwrap();
    assert_eq!(stored.status, ExecutionStatus::Ready);
    assert!(stored.dispatch_not_before.is_none());
    assert!(wait_source(&db, &successor.id).is_none());
    assert!(stored.dispatch_wait_reason.is_none());
    assert_eq!(stored.transient_failure_count, 0);
}

#[test]
fn disabled_stall_move_keeps_bedrock_retry_exhaustion_with_an_alternative() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 99, 1);
    db.set_provider_stall_move(false).unwrap();
    let product = create_test_product(&db);
    let first = seed_live_bedrock(&db, &product.id, 1).remove(0);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET transient_failure_count = 3 WHERE id = ?1",
            [&first],
        )
        .unwrap();
    let at = now();
    assert!(matches!(
        db.requeue_provider_limit(&first, DRIVER_SLUG_BEDROCK, &bedrock_429_signal(at), at, "terminal 429")
            .unwrap(),
        crate::ProviderLimitRequeue::RetryBudgetExhausted
    ));
    assert_eq!(db.get_execution(&first).unwrap().status, ExecutionStatus::Failed);
}

#[test]
fn batch_reviewer_with_long_retry_hint_is_not_moved_or_excluded() {
    use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
    let (_dir, db) = open_db();
    fund_bedrock(&db, 50, 50);
    let product = create_test_product(&db);
    let root = create_test_chore(&db, &product.id, "reviewed task");
    let reviewer = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET driver = 'codex' WHERE id = ?1",
        [&reviewer.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at) \
         VALUES ('stall-batch',?1,'base','{}','1','pre_merge',1,'https://github.com/org/repo/pull/1','collecting','head','1')",
        [&root.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_batch_members(id,batch_id,attempt,created_at,provider_effort,requested_driver,resolved_model,role,status,updated_at,execution_id) \
         VALUES ('stall-member','stall-batch',1,'1','medium','codex','synthetic','supervisor','pending','1',?1)",
        [&reviewer.id],
    )
    .unwrap();
    drop(conn);

    let start = now();
    let signal = ProviderLimitSignal {
        kind: ProviderLimitKind::RateLimit,
        provider_message: "rate limited".into(),
        reset_epoch_s: None,
        retry_after_secs: Some(12 * 60),
    };
    assert!(
        !db.provider_move_available(&reviewer.id, "codex", Some(12 * 60), start)
            .unwrap()
    );
    let moved = crate::driver::provider_move::begin_move_in(&db.connect().unwrap(), &reviewer, "codex", &signal, start)
        .unwrap();
    assert!(!moved);
    assert!(
        db.get_metadata(&boss_provider_stall::exclusion_key(&root.id))
            .unwrap()
            .is_none(),
        "batch reviewer must not record an exclusion on the reviewed work item"
    );
    let member = db.review_batch_member_for_execution(&reviewer.id).unwrap().unwrap();
    assert_eq!(member.attempt, 1);
    assert_eq!(member.requested_driver, "codex");
}

#[test]
fn removing_the_alternative_after_a_move_holds_dispatch_instead_of_returning() {
    use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
    let (_dir, db) = open_db();
    fund_bedrock(&db, 99, 1);
    let product = create_test_product(&db);
    let first = seed_live_bedrock(&db, &product.id, 1).remove(0);
    let start = now();
    let moved = db
        .requeue_provider_limit(
            &first,
            DRIVER_SLUG_BEDROCK,
            &ProviderLimitSignal {
                kind: ProviderLimitKind::RateLimit,
                provider_message: "rate limited".into(),
                reset_epoch_s: None,
                retry_after_secs: Some(15 * 60),
            },
            start,
            "terminal 429",
        )
        .unwrap()
        .successor()
        .unwrap();

    // Remove the alternative after the move and before dispatch.
    fund_bedrock(&db, 100, 0);

    let err = crate::driver_allocation::decide_execution_driver_for_probe(
        &db.connect().unwrap(),
        &moved.work_item_id,
        moved.kind,
        None,
    )
    .err()
    .expect("must hold dispatch instead of returning to the excluded provider");
    let wait = err
        .downcast_ref::<crate::driver_exhaustion::DriverAllocationWait>()
        .expect("must return DriverAllocationWait");
    assert!(wait.provider_rate_limit_exclusion);
    assert_eq!(wait.drivers, vec![DRIVER_SLUG_BEDROCK.to_owned()]);
    assert!(wait.until_epoch_s > start);
}

#[test]
fn tool_completion_before_terminal_provider_limit_restarts_the_stall_clock() {
    let (_dir, db) = open_db();
    fund_bedrock(&db, 99, 1);
    let product = create_test_product(&db);
    let first = seed_live_bedrock(&db, &product.id, 1).remove(0);
    let start = now();

    db.observe_provider_refusal(
        &first,
        boss_provider_stall::Refusal {
            driver: DRIVER_SLUG_BEDROCK,
            tool_ended_at: Some("2027-01-01T00:00:00Z"),
            retry_after_secs: None,
            now: start,
        },
    )
    .unwrap();
    // Simulate a tool completing since the last sweep, settled immediately
    // before the terminal provider-limit requeue.
    db.settle_provider_stall(&first, Some("2027-01-01T00:05:00Z"), false)
        .unwrap();
    let exec = db.get_execution(&first).unwrap();
    let moved = crate::driver::provider_move::begin_move_in(
        &db.connect().unwrap(),
        &exec,
        DRIVER_SLUG_BEDROCK,
        &bedrock_429_signal(start + 601),
        start + 601,
    )
    .unwrap();
    assert!(!moved, "a completed tool call restarted the stall clock");
}
