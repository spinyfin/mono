use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::{REASON_ALLOCATION, REASON_ALLOCATION_OVERFLOW, REASON_ALLOCATION_WAIT, REASON_EXPLICIT, WorkDb};
use boss_engine_driver::kiro::credit_rate_limit::MESSAGE;
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_KIRO_CONCURRENCY;
use boss_protocol::{DRIVER_SLUG_CLAUDE, DRIVER_SLUG_KIRO, DriverTrafficSplit, KiroConcurrencyLimit};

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
    db.observe_kiro_credit_rate_limit(execution_id, MESSAGE, now).unwrap()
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
    let status = signal(&db, &live[0], now());
    assert_eq!(status.occupancy, 2);
    assert_eq!(status.limit, 1);
}
