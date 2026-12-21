//! Host-timing monitor persistence against a real [`WorkDb`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use boss_event_bus::Event;
use boss_host_suspension::{
    ClockError, ClockPairKind, ClockUnits, FakeHostClock, HostClock, HostClockSample, HostIdentity, LOCAL_HOST_ID,
};
use rusqlite::Connection;

use crate::host_timing::{HostTimingConfig, spawn_with_store};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::{
    EngineAvailabilityKind, EngineHostSessionExitKind, HOST_TIMING_WINDOW_QUERY_MAX, HostClockSampleTrigger,
    HostTimingWindowQuery, StoredHostTimingBracketOutcome,
};
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus};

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
    monitor.record_shutdown("test").await;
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

/// Auto-advancing clock used to test concurrent poll/event interleaving: each
/// `sample()` advances wall/continuous/awake by 10ms so any out-of-order
/// persistence is immediately visible in the persisted sample & bracket chain.
struct SteppingHostClock {
    step: AtomicU64,
}

impl SteppingHostClock {
    fn new() -> Self {
        Self {
            step: AtomicU64::new(0),
        }
    }
}

impl HostClock for SteppingHostClock {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        let n = self.step.fetch_add(1, Ordering::SeqCst);
        let wall_unix_ms = BASE_WALL_MS + (n as i64) * 10;
        let ns = n * 10_000_000;
        // Brief yield to maximize interleaving pressure across worker threads.
        std::thread::yield_now();
        Ok(HostClockSample::builder()
            .identity(HostIdentity::new(LOCAL_HOST_ID, "boot-1"))
            .clock_pair(ClockPairKind::Synthetic)
            .units(ClockUnits::Nanoseconds)
            .wall_unix_ms(wall_unix_ms)
            .continuous_ns(ns)
            .awake_ns(ns)
            .read_uncertainty_ns(1_000)
            .build())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_polling_serializes_brackets_and_observation_order() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let monitor = Arc::new(spawn_with_store(
        Box::new(SteppingHostClock::new()),
        HostTimingConfig {
            interval: Duration::from_secs(60),
            ..HostTimingConfig::default()
        },
        Arc::clone(&db),
        Arc::clone(&event_bus),
    ));

    let mut handles = Vec::new();
    for worker in 0..4 {
        let monitor = Arc::clone(&monitor);
        let bus = Arc::clone(&event_bus);
        handles.push(tokio::spawn(async move {
            for i in 0..15 {
                let _ = monitor.poll_now("periodic");
                bus.publish(Event::ExecutionTerminal {
                    execution_id: format!("exec-{worker}-{i}"),
                    task_id: format!("task-{worker}-{i}"),
                    host_id: LOCAL_HOST_ID.to_owned(),
                    pool_claim: None,
                });
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Wait for all 60 event-driven samples + 60 manual polls + 1 startup = 121 samples.
    let expected_samples = 1 + 4 * 15 * 2;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let samples = db.list_host_clock_samples(window()).unwrap();
        if samples.len() >= expected_samples {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for concurrent samples: got {}/{expected_samples}",
            samples.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    monitor.abort();

    // Query in SQLite insertion (rowid) order to verify strict serialization.
    let conn = Connection::open(db.path()).unwrap();
    let sample_rows: Vec<(String, i64)> = {
        let mut stmt = conn
            .prepare("SELECT id, continuous_ns FROM host_clock_samples ORDER BY rowid ASC")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(sample_rows.len(), expected_samples);
    for pair in sample_rows.windows(2) {
        assert!(
            pair[1].1 > pair[0].1,
            "persisted samples must have strictly monotonic continuous_ns in insertion order: {pair:?}"
        );
    }

    let bracket_rows: Vec<(Option<String>, Option<String>)> = {
        let mut stmt = conn
            .prepare("SELECT start_sample_id, end_sample_id FROM host_suspension_brackets ORDER BY rowid ASC")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(bracket_rows.len(), expected_samples - 1);
    for (idx, (start_id, end_id)) in bracket_rows.iter().enumerate() {
        assert_eq!(
            start_id.as_deref(),
            Some(sample_rows[idx].0.as_str()),
            "bracket {idx} start_sample_id must equal immediately preceding persisted sample"
        );
        assert_eq!(
            end_id.as_deref(),
            Some(sample_rows[idx + 1].0.as_str()),
            "bracket {idx} end_sample_id must equal the newly persisted sample"
        );
    }

    let session = db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap();
    assert_eq!(
        session.last_observed_continuous_ns,
        sample_rows.last().unwrap().1 as u64,
        "session last_observed_continuous_ns must match the last persisted sample"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_clock_error_closes_session_as_uncertain_exit_without_confirmed_timestamp() {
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
    assert_eq!(last_observed, BASE_WALL_MS + 5_000);

    // Advance time, then fail the shutdown clock read.
    clock.advance_awake(Duration::from_secs(10));
    clock.set_error(Some(ClockError::SyscallFailed {
        call: "CLOCK_MONOTONIC_RAW",
        errno: Some(libc::EIO),
        detail: "injected shutdown read error".to_owned(),
    }));
    first.record_shutdown("test").await;

    let closed = db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap();
    assert_eq!(
        closed.exit_kind,
        EngineHostSessionExitKind::UncertainExit,
        "failed shutdown read must not record orderly_shutdown"
    );
    assert!(
        closed.shutdown_wall_unix_ms.is_none(),
        "failed shutdown read must not copy stale last_observed into shutdown_wall_unix_ms"
    );

    // Clear the clock error and restart: availability interval must be unconfirmed.
    clock.set_error(None);
    clock.advance_awake(Duration::from_secs(20));
    let second = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    let intervals = db.list_engine_availability_intervals(window()).unwrap();
    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0].kind, EngineAvailabilityKind::UncertainExit);
    assert!(!intervals[0].confirmed);
    assert_eq!(intervals[0].lower_bound_wall_unix_ms, last_observed);
    second.abort();
}

#[tokio::test(start_paused = true)]
async fn shutdown_persistence_error_does_not_claim_orderly_shutdown() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);

    clock.advance_awake(Duration::from_secs(5));
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    // Inject a DB failure specifically on the shutdown sample write.
    let conn = Connection::open(db.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_shutdown_sample
         BEFORE INSERT ON host_clock_samples
         WHEN NEW.trigger = 'shutdown'
         BEGIN
             SELECT RAISE(ABORT, 'injected shutdown persist failure');
         END;",
    )
    .unwrap();

    clock.advance_awake(Duration::from_secs(10));
    monitor.record_shutdown("test").await;

    let closed = db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap();
    assert_eq!(
        closed.exit_kind,
        EngineHostSessionExitKind::UncertainExit,
        "failed shutdown persistence must fall back to uncertain_exit, never orderly_shutdown"
    );
    assert!(closed.shutdown_wall_unix_ms.is_none());
    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        !samples
            .iter()
            .any(|sample| sample.trigger == HostClockSampleTrigger::Shutdown),
        "failed atomic shutdown must not leave a partial shutdown sample"
    );
}

#[tokio::test(start_paused = true)]
async fn transient_first_session_failure_recovers_on_later_sample() {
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
    first.record_shutdown("test").await;
    let shutdown_wall = db
        .latest_engine_host_session(LOCAL_HOST_ID)
        .unwrap()
        .unwrap()
        .shutdown_wall_unix_ms
        .expect("orderly shutdown records a shutdown wall");

    let conn = Connection::open(db.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_first_session
         BEFORE INSERT ON engine_host_sessions
         BEGIN
             SELECT RAISE(ABORT, 'transient db failure');
         END;",
    )
    .unwrap();

    clock.advance_awake(Duration::from_secs(10));
    let observed_live_wall = shutdown_wall + 10_000;
    let monitor = spawn_with_store(
        Box::new(clock.clone()),
        config(),
        Arc::clone(&db),
        Arc::clone(&event_bus),
    );
    // Initial sample succeeded in-memory, but DB session creation failed.
    assert_eq!(monitor.diagnostics().samples_taken, 1);
    assert_eq!(
        db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap().exit_kind,
        EngineHostSessionExitKind::OrderlyShutdown
    );

    clock.advance_awake(Duration::from_secs(10));
    conn.execute_batch("DROP TRIGGER fail_first_session;").unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    let session = db
        .latest_engine_host_session(LOCAL_HOST_ID)
        .unwrap()
        .expect("persistence must recover and open a session on a later sample");
    assert_eq!(session.exit_kind, EngineHostSessionExitKind::Live);
    assert_eq!(
        session.started_at_wall_unix_ms, observed_live_wall,
        "late session open must use the first successfully read sample as the startup anchor"
    );

    let intervals = db.list_engine_availability_intervals(window()).unwrap();
    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0].kind, EngineAvailabilityKind::OrderlyUnavailable);
    assert!(intervals[0].confirmed);
    assert_eq!(intervals[0].upper_bound_wall_unix_ms, observed_live_wall);
    assert!(
        !(intervals[0].lower_bound_wall_unix_ms < observed_live_wall
            && observed_live_wall < intervals[0].upper_bound_wall_unix_ms),
        "confirmed unavailability must not cover the earlier observed-live timestamp; got {:?}",
        intervals[0]
    );

    let samples = db.list_host_clock_samples(window()).unwrap();
    let startup_count = samples
        .iter()
        .filter(|sample| sample.trigger == HostClockSampleTrigger::Startup)
        .count();
    assert_eq!(
        startup_count, 2,
        "each process stores one startup sample; got {samples:?}"
    );

    // Next periodic tick persists a bracket anchored to the newly opened session.
    clock.advance_awake(Duration::from_secs(5));
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let brackets = db.list_host_suspension_brackets(window()).unwrap();
    assert!(!brackets.is_empty());
    monitor.abort();
}

#[tokio::test(start_paused = true)]
async fn execution_boundary_capture_survives_mailbox_overflow_and_rapid_status_coalescing() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(
        Box::new(clock.clone()),
        config(),
        Arc::clone(&db),
        Arc::clone(&event_bus),
    );
    tokio::task::yield_now().await;

    // Rapid same-key ExecutionStatusChanged: "running" immediately followed by
    // "waiting_human" before the subscriber wakes up would coalesce and lose
    // "running" on the bounded bus, but must be preserved here.
    event_bus.publish(Event::ExecutionStatusChanged {
        execution_id: "exec-rapid".to_owned(),
        task_id: "task-rapid".to_owned(),
        status: "running".to_owned(),
    });
    event_bus.publish(Event::ExecutionStatusChanged {
        execution_id: "exec-rapid".to_owned(),
        task_id: "task-rapid".to_owned(),
        status: "waiting_human".to_owned(),
    });

    // Burst > 256 ExecutionTerminal events without yielding to exceed the
    // default bounded mailbox capacity.
    const BURST: usize = 300;
    for i in 0..BURST {
        event_bus.publish(Event::ExecutionTerminal {
            execution_id: format!("exec-burst-{i}"),
            task_id: format!("task-burst-{i}"),
            host_id: LOCAL_HOST_ID.to_owned(),
            pool_claim: None,
        });
    }

    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        samples.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionStart
                && sample.execution_id.as_deref() == Some("exec-rapid")
        }),
        "rapid running->waiting_human transition must not coalesce away execution_start"
    );
    let burst_end_count = samples
        .iter()
        .filter(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionEnd
                && sample
                    .execution_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("exec-burst-"))
        })
        .count();
    assert_eq!(
        burst_end_count, BURST,
        "all {BURST} execution_end events in a >256 burst must be captured without drops"
    );
    monitor.abort();
}

#[tokio::test(start_paused = true)]
async fn aborted_monitor_recovers_live_execution_with_fresh_execution_recovery_sample() {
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
    tokio::task::yield_now().await;

    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "live-recovery");
    let execution = create_ready_chore_execution(&db, &task.id);
    clock.advance_awake(Duration::from_secs(2));
    db.start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    first.abort();

    clock.advance_awake(Duration::from_secs(20));
    let second = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    let second_session = db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap();

    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        samples
            .iter()
            .any(|sample| { sample.trigger == HostClockSampleTrigger::Recovery && sample.execution_id.is_none() }),
        "cross-session recovery must store the copied previous-session anchor with execution_id=None"
    );
    assert!(
        samples.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionRecovery
                && sample.execution_id.as_deref() == Some(execution.id.as_str())
                && sample.sample.wall_unix_ms >= second_session.started_at_wall_unix_ms
        }),
        "restart recovery must persist a fresh execution_recovery sample for live executions at or after new session start; got {samples:?}"
    );
    second.abort();
}

#[tokio::test(start_paused = true)]
async fn failed_persist_does_not_pair_next_outcome_with_stale_start_sample() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);

    clock.advance_awake(Duration::from_secs(5));
    monitor.poll_now("periodic").unwrap();
    let after_first = db.list_host_clock_samples(window()).unwrap();
    assert_eq!(after_first.len(), 2);
    let durable_id = after_first[1].id.clone();
    let durable_wall = after_first[1].sample.wall_unix_ms;

    let conn = Connection::open(db.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_intermediate_sample
         BEFORE INSERT ON host_clock_samples
         BEGIN
             SELECT RAISE(ABORT, 'injected intermediate persist failure');
         END;",
    )
    .unwrap();

    clock.advance_awake(Duration::from_secs(5));
    clock.advance_asleep(Duration::from_secs(60));
    let _ = monitor.poll_now("periodic");
    assert_eq!(db.list_host_clock_samples(window()).unwrap().len(), 2);

    conn.execute_batch("DROP TRIGGER fail_intermediate_sample;").unwrap();
    clock.advance_awake(Duration::from_secs(5));
    monitor.poll_now("periodic").unwrap();

    let samples = db.list_host_clock_samples(window()).unwrap();
    assert_eq!(samples.len(), 3);
    let recovered = samples.last().unwrap();
    let brackets = db.list_host_suspension_brackets(window()).unwrap();
    let last_bracket = brackets.last().expect("durable recovery must store a bracket");
    assert_eq!(last_bracket.start_sample_id.as_deref(), Some(durable_id.as_str()));
    assert_eq!(last_bracket.end_sample_id.as_deref(), Some(recovered.id.as_str()));
    assert_eq!(last_bracket.start_wall_unix_ms, durable_wall);
    assert_eq!(last_bracket.end_wall_unix_ms, recovered.sample.wall_unix_ms);
    assert_eq!(last_bracket.outcome, StoredHostTimingBracketOutcome::Measured);
    assert_eq!(
        last_bracket.measured.as_ref().unwrap().suspended_ms(),
        60_000,
        "failed intermediate sample must not drop the measured suspension"
    );

    conn.execute_batch(
        "CREATE TRIGGER fail_intermediate_sample
         BEFORE INSERT ON host_clock_samples
         BEGIN
             SELECT RAISE(ABORT, 'injected intermediate persist failure');
         END;",
    )
    .unwrap();
    clock.reboot("boot-2", Duration::from_secs(30));
    let _ = monitor.poll_now("periodic");
    conn.execute_batch("DROP TRIGGER fail_intermediate_sample;").unwrap();
    clock.advance_awake(Duration::from_secs(1));
    monitor.poll_now("periodic").unwrap();

    let after_reboot = db.list_host_clock_samples(window()).unwrap();
    let reboot_end = after_reboot.last().unwrap();
    let reboot_brackets = db.list_host_suspension_brackets(window()).unwrap();
    let reboot_bracket = reboot_brackets.last().unwrap();
    assert_eq!(reboot_bracket.start_sample_id.as_deref(), Some(recovered.id.as_str()));
    assert_eq!(reboot_bracket.end_sample_id.as_deref(), Some(reboot_end.id.as_str()));
    assert_eq!(reboot_bracket.outcome, StoredHostTimingBracketOutcome::Discontinuity);

    conn.execute_batch(
        "CREATE TRIGGER fail_intermediate_sample
         BEFORE INSERT ON host_clock_samples
         WHEN NEW.trigger != 'shutdown'
         BEGIN
             SELECT RAISE(ABORT, 'injected intermediate persist failure');
         END;",
    )
    .unwrap();
    clock.advance_awake(Duration::from_secs(1));
    let _ = monitor.poll_now("periodic");
    conn.execute_batch("DROP TRIGGER fail_intermediate_sample;").unwrap();
    monitor.record_shutdown("test").await;

    let shutdown_samples = db.list_host_clock_samples(window()).unwrap();
    let shutdown = shutdown_samples
        .iter()
        .find(|sample| sample.trigger == HostClockSampleTrigger::Shutdown)
        .expect("orderly shutdown sample");
    let shutdown_brackets = db.list_host_suspension_brackets(window()).unwrap();
    let shutdown_bracket = shutdown_brackets
        .iter()
        .find(|bracket| bracket.end_sample_id.as_deref() == Some(shutdown.id.as_str()))
        .expect("shutdown bracket");
    assert_eq!(
        shutdown_bracket.start_sample_id.as_deref(),
        Some(reboot_end.id.as_str()),
        "shutdown must pair with the last durably persisted sample, not a failed in-memory reading"
    );
}

#[tokio::test(start_paused = true)]
async fn progression_run_start_persists_execution_start_or_uncertain_marker() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    tokio::task::yield_now().await;

    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "progression-timing");
    let created = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    clock.advance_awake(Duration::from_millis(10));
    db.start_progression_run_on_local_host(&created.id, "progression-1", "/tmp/progression-timing", true)
        .unwrap();
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        samples.iter().any(|sample| {
            matches!(
                sample.trigger,
                HostClockSampleTrigger::ExecutionStart | HostClockSampleTrigger::ExecutionUncertain
            ) && sample.execution_id.as_deref() == Some(created.id.as_str())
        }),
        "progression run start must persist execution_start or an explicit uncertain marker; got {samples:?}"
    );
    monitor.abort();
}

#[tokio::test(start_paused = true)]
async fn periodic_reconcile_records_uncertain_marker_for_uncaptured_running_execution() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);

    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "uncaptured-start");
    let execution = create_ready_chore_execution(&db, &task.id);
    let conn = Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE work_executions
         SET status = 'running', host_id = 'local', started_at = COALESCE(started_at, strftime('%s','now'))
         WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();

    clock.advance_awake(Duration::from_secs(5));
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        samples.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionUncertain
                && sample.execution_id.as_deref() == Some(execution.id.as_str())
        }),
        "periodic reconcile must store an explicit uncertain marker, never a fabricated start; got {samples:?}"
    );
    monitor.abort();
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_queued_terminal_event_without_yielding() {
    let (_dir, db) = open_db();
    let event_bus = Arc::clone(db.event_bus());
    let db = Arc::new(db);
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let monitor = spawn_with_store(
        Box::new(clock.clone()),
        config(),
        Arc::clone(&db),
        Arc::clone(&event_bus),
    );

    event_bus.publish(Event::ExecutionTerminal {
        execution_id: "exec-drain".to_owned(),
        task_id: "task-drain".to_owned(),
        host_id: LOCAL_HOST_ID.to_owned(),
        pool_claim: None,
    });
    monitor.record_shutdown("test").await;

    let samples = db.list_host_clock_samples(window()).unwrap();
    assert!(
        samples.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionEnd
                && sample.execution_id.as_deref() == Some("exec-drain")
        }),
        "orderly shutdown must drain queued execution_end before closing the session; got {samples:?}"
    );

    clock.advance_awake(Duration::from_secs(20));
    let restarted = spawn_with_store(Box::new(clock.clone()), config(), Arc::clone(&db), event_bus);
    let after_restart = db.list_host_clock_samples(window()).unwrap();
    assert!(
        after_restart.iter().any(|sample| {
            sample.trigger == HostClockSampleTrigger::ExecutionEnd
                && sample.execution_id.as_deref() == Some("exec-drain")
        }),
        "drained execution_end must survive restart; got {after_restart:?}"
    );
    restarted.abort();
}
