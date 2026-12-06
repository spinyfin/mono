//! Host-timing monitor persistence against a real [`WorkDb`].

use std::sync::Arc;
use std::time::Duration;

use boss_host_suspension::{FakeHostClock, LOCAL_HOST_ID};

use crate::host_timing::{HostTimingConfig, spawn_with_store};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::{
    EngineAvailabilityKind, EngineHostSessionExitKind, HOST_TIMING_WINDOW_QUERY_MAX, HostClockSampleTrigger,
    HostTimingWindowQuery, StoredHostTimingBracketOutcome,
};

const BASE_WALL_MS: i64 = 1_796_400_000_000;

fn window() -> HostTimingWindowQuery {
    HostTimingWindowQuery::builder()
        .host_id(LOCAL_HOST_ID)
        .start_wall_unix_ms(0)
        .end_wall_unix_ms(i64::MAX)
        .limit(HOST_TIMING_WINDOW_QUERY_MAX)
        .build()
}

fn config() -> HostTimingConfig {
    HostTimingConfig {
        interval: Duration::from_secs(5),
        ..HostTimingConfig::default()
    }
}

#[tokio::test(start_paused = true)]
async fn monitor_persists_startup_periodic_sleep_and_orderly_shutdown() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);

    let session = db
        .latest_engine_host_session(LOCAL_HOST_ID)
        .unwrap()
        .expect("startup must open a live session");
    assert_eq!(session.exit_kind, EngineHostSessionExitKind::Live);
    let samples = db.list_host_clock_samples(window()).unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].trigger, HostClockSampleTrigger::Startup);

    clock.advance_awake(Duration::from_secs(5));
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let after_awake = db.list_host_clock_samples(window()).unwrap();
    assert_eq!(after_awake.len(), 2);
    assert_eq!(after_awake[1].trigger, HostClockSampleTrigger::Periodic);
    let awake_brackets = db.list_host_suspension_brackets(window()).unwrap();
    assert_eq!(awake_brackets.len(), 1);
    assert_eq!(awake_brackets[0].outcome, StoredHostTimingBracketOutcome::Measured);
    assert_eq!(awake_brackets[0].measured.as_ref().unwrap().suspended_ms(), 0);

    clock.advance_awake(Duration::from_secs(5));
    clock.advance_asleep(Duration::from_secs(240));
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let sleep_brackets = db.list_host_suspension_brackets(window()).unwrap();
    assert_eq!(sleep_brackets.len(), 2);
    let sleep = sleep_brackets[1].measured.as_ref().unwrap();
    assert_eq!(sleep.suspended_ms(), 240_000);
    let encoded = serde_json::to_value(sleep).unwrap();
    assert!(encoded.get("sleep_start").is_none());
    assert!(encoded.get("sleep_end").is_none());

    clock.advance_awake(Duration::from_secs(2));
    clock.advance_asleep(Duration::from_secs(30));
    monitor.record_shutdown("test");
    let closed = db
        .latest_engine_host_session(LOCAL_HOST_ID)
        .unwrap()
        .expect("shutdown must keep the session");
    assert_eq!(closed.exit_kind, EngineHostSessionExitKind::OrderlyShutdown);
    let shutdown_samples = db.list_host_clock_samples(window()).unwrap();
    assert_eq!(
        shutdown_samples.last().unwrap().trigger,
        HostClockSampleTrigger::Shutdown
    );
    monitor.abort();
}

#[tokio::test(start_paused = true)]
async fn aborted_monitor_recovers_as_uncertain_exit_on_next_start() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let first = spawn_with_store(
        Box::new(clock.clone()),
        config(),
        Arc::clone(&db),
        Arc::clone(&event_bus),
    );
    clock.advance_awake(Duration::from_secs(5));
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let last_observed = db
        .latest_engine_host_session(LOCAL_HOST_ID)
        .unwrap()
        .unwrap()
        .last_observed_wall_unix_ms;
    first.abort();

    clock.advance_awake(Duration::from_secs(20));
    let second = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    let sessions_live = db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap();
    assert_eq!(sessions_live.exit_kind, EngineHostSessionExitKind::Live);
    let intervals = db.list_engine_availability_intervals(window()).unwrap();
    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0].kind, EngineAvailabilityKind::UncertainExit);
    assert!(!intervals[0].confirmed);
    assert_eq!(intervals[0].lower_bound_wall_unix_ms, last_observed);
    assert_eq!(
        intervals[0].upper_bound_wall_unix_ms,
        sessions_live.started_at_wall_unix_ms
    );
    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        samples
            .iter()
            .any(|sample| sample.trigger == HostClockSampleTrigger::Recovery),
        "crash recovery must copy the last observed sample rather than invent a crash instant"
    );
    second.abort();
}

#[tokio::test(start_paused = true)]
async fn run_start_and_terminal_events_persist_execution_boundary_samples() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    tokio::task::yield_now().await;

    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "timing");
    let execution = create_ready_chore_execution(&db, &task.id);
    clock.advance_awake(Duration::from_millis(10));
    db.start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    let after_start = db.list_host_clock_samples(window()).unwrap();
    assert!(
        after_start.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionStart
                && sample.execution_id.as_deref() == Some(&execution.id)
        }),
        "run start must persist an execution_start sample; got {after_start:?}"
    );

    clock.advance_awake(Duration::from_millis(10));
    db.mark_execution_orphaned(&execution.id, "test terminal").unwrap();
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    let after_end = db.list_host_clock_samples(window()).unwrap();
    assert!(
        after_end.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionEnd
                && sample.execution_id.as_deref() == Some(&execution.id)
        }),
        "terminal execution must persist an execution_end sample; got {after_end:?}"
    );
    monitor.abort();
}

#[tokio::test(start_paused = true)]
async fn window_query_from_monitor_ledger_stays_bounded() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    for _ in 0..4 {
        clock.advance_awake(Duration::from_secs(5));
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
    }
    let limited = db
        .list_host_clock_samples(
            HostTimingWindowQuery::builder()
                .host_id(LOCAL_HOST_ID)
                .start_wall_unix_ms(0)
                .end_wall_unix_ms(i64::MAX)
                .limit(2)
                .build(),
        )
        .unwrap();
    assert_eq!(limited.len(), 2);
    monitor.abort();
}
