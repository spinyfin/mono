use super::*;
use crate::WorkDb;
use crate::test_support::log_capture;

#[test]
fn statement_counter_counts_cached_and_nested_queries_and_clears_its_callback() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let read = || conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)).unwrap();
    let (_, count) = count_statements(&conn, || {
        assert_eq!(read(), 1);
        conn.prepare_cached("SELECT 2")
            .unwrap()
            .query_row([], |_| Ok(()))
            .unwrap();
        assert_eq!(read(), 1);
    });
    assert_eq!(count, 3);
    assert_eq!(read(), 1);
    assert_eq!(count_statements(&conn, read), (1, 1));
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        count_statements(&conn, || panic!("projection failed"));
    }));
    assert!(panic.is_err());
    assert_eq!(read(), 1);
}

#[tokio::test]
async fn attributed_hold_excludes_non_sql_work_from_query_time() {
    let logs = log_capture::install();
    let directory = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(directory.path().join("timing.db")).unwrap();
    let from = logs.lock().len();
    Attribution {
        verb: "diagnostic_slow_section".into(),
        request_id: "request-timing".into(),
        session_id: "session-timing".into(),
        background: String::new(),
    }
    .scope(async {
        let conn = db.connect().unwrap();
        conn.query_row("SELECT 1", [], |_| Ok(())).unwrap();
        let id = unsafe { conn.handle() } as usize;
        let before = ACTIVE.with_borrow(|active| active[&id].query_time());
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(before, ACTIVE.with_borrow(|active| active[&id].query_time()));
    })
    .await;
    let text = String::from_utf8_lossy(&logs.lock()[from..]).into_owned();
    let line = text
        .lines()
        .find(|line| line.contains("diagnostic_slow_section") && line.contains("work DB connection lock timing"))
        .unwrap();
    assert!(
        line.contains("request-timing") && line.contains("session-timing"),
        "{line}"
    );
    let number = |field: &str| -> f64 {
        line.split_once(field)
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let query_ms = number("query_ms=");
    let held_ms = number("held_ms=");
    assert!(query_ms > 0.0, "{line}");
    assert!(
        held_ms - query_ms >= 100.0,
        "non-SQL work must not count as query time: {line}"
    );
}

#[tokio::test]
async fn busy_names_actual_writer_and_counts_rate_limited_failures() {
    let logs = log_capture::install();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("busy.db");
    let writer = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let reader = WorkDb::open_existing(path).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let release = barrier.clone();
    let from = logs.lock().len();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(
            Attribution {
                background: "diagnostic_writer".into(),
                ..Attribution::default()
            }
            .scope(async {
                let mut conn = writer.connect_new().unwrap();
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                assert!(holder_snapshot().iter().any(|line| line.contains("diagnostic_writer")));
                release.wait();
                release.wait();
                tx.rollback().unwrap();
                assert!(holder_snapshot().iter().all(|line| !line.contains("diagnostic_writer")));
            }),
        );
    });
    barrier.wait();
    std::thread::sleep(Duration::from_millis(20));
    Attribution {
        verb: "diagnostic_busy".into(),
        request_id: "busy-request".into(),
        session_id: "busy-session".into(),
        background: String::new(),
    }
    .scope(async {
        let conn = reader.connect().unwrap();
        conn.busy_timeout(Duration::ZERO).unwrap();
        let id = unsafe { conn.handle() } as usize;
        let caller = ACTIVE.with_borrow(|active| active[&id].caller);
        let before = BUSY.lock().unwrap().get(caller).map_or(0, |count| count.total);
        for _ in 0..3 {
            let error = conn.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
            // A later successful statement must not hide the failed statement.
            conn.query_row("SELECT 1", [], |_| Ok(())).unwrap();
        }
        let counts = BUSY.lock().unwrap();
        assert_eq!(counts[caller].total - before, 3);
        assert_eq!(counts[caller].suppressed, 2);
        assert_eq!(reader.persona_metrics.counter_value("work_database_busy"), Some(3));
    })
    .await;
    barrier.wait();
    thread.join().unwrap();
    let text = String::from_utf8_lossy(&logs.lock()[from..]).into_owned();
    let lines: Vec<_> = text
        .lines()
        .filter(|line| line.contains("diagnostic_busy") && line.contains("SQLITE_BUSY holder diagnostic"))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(
        lines[0].contains("diagnostic_writer") && lines[0].contains("held_ms="),
        "{}",
        lines[0]
    );
    let holder_ms: u64 = lines[0]
        .split_once("held_ms=")
        .unwrap()
        .1
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap();
    assert!(holder_ms >= 20, "{}", lines[0]);
    assert!(
        lines[0].contains("busy-request") && lines[0].contains("busy-session"),
        "{}",
        lines[0]
    );
    assert!(
        HOLDERS
            .lock()
            .unwrap()
            .values()
            .all(|holder| holder.attribution.background != "diagnostic_writer")
    );
}

#[tokio::test]
async fn spawned_work_inherits_the_request_context() {
    Attribution {
        verb: "inherited_request".into(),
        ..Attribution::default()
    }
    .scope(async {
        spawn(async {
            assert_eq!(CONTEXT.with(|context| context.verb.clone()), "inherited_request");
        })
        .await
        .unwrap();
    })
    .await;
    spawn(async {
        assert!(CONTEXT.with(|context| context.background.contains("db_diagnostics/tests.rs")));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn attributed_background_work_drains_with_the_engine_scope() {
    let mut task = None;
    Attribution {
        verb: "shutdown_request".into(),
        ..Attribution::default()
    }
    .scope(boss_task_scope::run(async {
        let (started, ready) = tokio::sync::oneshot::channel();
        task = Some(spawn(async move {
            assert_eq!(CONTEXT.with(|context| context.verb.clone()), "shutdown_request");
            started.send(()).unwrap();
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }));
        ready.await.unwrap();
    }))
    .await;
    assert!(task.unwrap().await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn blocking_work_inherits_the_request_context() {
    Attribution {
        verb: "blocking_request".into(),
        ..Attribution::default()
    }
    .scope(async {
        spawn_blocking(|| assert_eq!(CONTEXT.with(|context| context.verb.clone()), "blocking_request"))
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn fixture_driver_attributes_work_db_statements_to_the_registration() {
    use boss_engine_callback_registry::{
        CallbackKind, CallbackOutcome, CallbackRegistry, FixtureDriver, RegistrationSpec, Schedule, StatementCoverage,
    };

    let directory = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(directory.path().join("callback-attribution.db")).unwrap();
    let registry = CallbackRegistry::new();

    let with_sql = {
        let db = db.clone();
        registry.register_fn(
            RegistrationSpec::new("with_sql", CallbackKind::Sweep, Schedule::Manual),
            move |_request| {
                let db = db.clone();
                async move {
                    let conn = db.connect().unwrap();
                    let one: i64 = conn.query_row("SELECT 1", [], |row| row.get(0)).unwrap();
                    assert_eq!(one, 1);
                    CallbackOutcome::active()
                }
            },
        )
    };
    let without_sql = registry.register_fn(
        RegistrationSpec::new("without_sql", CallbackKind::Sweep, Schedule::Manual),
        |_request| async { CallbackOutcome::completed() },
    );
    let with_blocking_sql = {
        let db = db.clone();
        registry.register_fn(
            RegistrationSpec::new("with_blocking_sql", CallbackKind::Sweep, Schedule::Manual),
            move |_request| {
                let db = db.clone();
                async move {
                    crate::db_diagnostics::spawn_blocking(move || {
                        let conn = db.connect().unwrap();
                        let one: i64 = conn.query_row("SELECT 2", [], |row| row.get(0)).unwrap();
                        assert_eq!(one, 2);
                    })
                    .await
                    .unwrap();
                    CallbackOutcome::active()
                }
            },
        )
    };
    let coverage = std::sync::Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry.clone(), coverage.clone());

    driver.invoke_all().await;

    assert!(
        coverage.statement_count(with_sql.id()) > 0,
        "the real work-db trace must attribute statements to the callback",
    );
    assert!(
        coverage.statement_count(with_blocking_sql.id()) > 0,
        "callback context must cross the work-db blocking boundary",
    );
    assert_eq!(coverage.statement_count(without_sql.id()), 0);
    let error = coverage.ensure_all_contributed(&registry).unwrap_err();
    assert_eq!(error.no_statements, vec![without_sql.id().clone()]);
}
