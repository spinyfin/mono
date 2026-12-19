use super::super::{WorkDb, registry};
use super::*;

#[test]
fn fleet_episode_upgrade_preserves_existing_data_and_reopens_idempotently() {
    let db = WorkDb::open_in_memory().unwrap();
    let id = super::super::schema_fleet_episodes::MIGRATION_ID;
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP TABLE fleet_episode_actions; DROP TABLE fleet_episodes;
            INSERT INTO metadata(key, value) VALUES ('fleet_upgrade_sentinel', 'keep')",
        )
        .unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [id])
            .unwrap();
    }
    db.init().unwrap();
    db.init().unwrap();
    let conn = db.connect().unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT value FROM metadata WHERE key = 'fleet_upgrade_sentinel'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "keep"
    );
    assert!(super::super::table_exists(&conn, "fleet_episodes").unwrap());
    assert!(super::super::table_exists(&conn, "fleet_episode_actions").unwrap());
    assert!(applied(&conn).unwrap().contains(id));
    assert!(
        conn.execute(
            "INSERT INTO fleet_episodes (id, condition_kind, scope_json, condition_json, opened_at, review_state)
        VALUES ('invalid', 'ci_stalled', '{}', '{}', 0, 'invalid')",
            []
        )
        .is_err()
    );
}

#[test]
fn fleet_escalation_upgrade_preserves_existing_data_and_reopens_idempotently() {
    let db = WorkDb::open_in_memory().unwrap();
    let id = super::super::schema_fleet_escalations::MIGRATION_ID;
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP TABLE fleet_escalation_refusals; DROP TABLE fleet_escalations;
            INSERT INTO metadata(key, value) VALUES ('fleet_esc_upgrade_sentinel', 'keep')",
        )
        .unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [id])
            .unwrap();
    }
    db.init().unwrap();
    db.init().unwrap();
    let conn = db.connect().unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT value FROM metadata WHERE key = 'fleet_esc_upgrade_sentinel'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "keep"
    );
    assert!(super::super::table_exists(&conn, "fleet_escalations").unwrap());
    assert!(super::super::table_exists(&conn, "fleet_escalation_refusals").unwrap());
    assert!(applied(&conn).unwrap().contains(id));
    conn.execute(
        "INSERT INTO fleet_episodes (id, condition_kind, scope_json, condition_json, opened_at)
         VALUES ('fleet_ep_check', 'ci_stalled', '{}', '{}', 100)",
        [],
    )
    .unwrap();
    assert!(
        conn.execute(
            "INSERT INTO fleet_escalations
             (id, episode_id, condition_kind, scope_json, condition_json, reviewer_note, source, status, requested_at)
             VALUES ('esc_bad', 'fleet_ep_check', 'ci_stalled', '{}', '{}', 'note', 'reviewer', 'bogus', 200)",
            []
        )
        .is_err()
    );
}

fn independent() -> [Migration; 2] {
    [
        Migration {
            id: "20261028_1200_alpha".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("CREATE TABLE alpha (value TEXT); INSERT INTO trace VALUES ('alpha')")?;
                Ok(())
            },
        },
        Migration {
            id: "20261028_1201_beta".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("CREATE TABLE beta (value TEXT); INSERT INTO trace VALUES ('beta')")?;
                Ok(())
            },
        },
    ]
}

fn trace(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT name FROM trace ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn independent_migrations_run_in_id_order_regardless_of_registry_order() {
    for reverse in [false, true] {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_LEDGER).unwrap();
        conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
        let mut migrations = independent();
        if reverse {
            migrations.reverse();
        }
        for _ in 0..2 {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            apply(&tx, &migrations, None).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(trace(&conn), ["alpha", "beta"]);
        assert_eq!(applied(&conn).unwrap().len(), 2);
    }
}

#[test]
fn earlier_id_added_later_is_still_applied() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
    let migrations = independent();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &migrations[1..], None).unwrap();
    tx.commit().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &migrations, None).unwrap();
    tx.commit().unwrap();
    assert_eq!(trace(&conn), ["beta", "alpha"]);
}

#[test]
fn bootstrap_last_integer_version_never_replays_legacy_migrations() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT); INSERT INTO metadata VALUES ('schema_version', '60')")
        .unwrap();
    let mut known: Vec<_> = registry::all()
        .into_iter()
        .filter(|m| m.legacy_version.is_some())
        .collect();
    for migration in &mut known {
        migration.apply = |_| panic!("an applied legacy migration was replayed");
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &known, Some(60)).unwrap();
    tx.commit().unwrap();
    assert_eq!(applied(&conn).unwrap(), known.iter().map(|m| m.id.clone()).collect());
    let before: Vec<(String, String)> = conn
        .prepare("SELECT id, applied_at FROM schema_migrations ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &known, None).unwrap();
    tx.commit().unwrap();
    let after: Vec<(String, String)> = conn
        .prepare("SELECT id, applied_at FROM schema_migrations ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(before, after);
}

#[test]
fn unknown_id_refuses_engine_startup_before_applying_pending_migrations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("future.db");
    let db = WorkDb::open(path.clone()).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "INSERT INTO schema_migrations VALUES ('20990101_0000_future', 'future');
         DELETE FROM schema_migrations WHERE id = '00000000_0000_v035_restore_reports';
         DROP TABLE execution_restore_reports;",
    )
    .unwrap();
    let before = applied(&conn).unwrap();
    drop(conn);
    drop(db);
    let error = WorkDb::open(path.clone())
        .err()
        .expect("unknown migration must reject startup");
    let message = format!("{error:#}");
    assert!(
        message.contains("20990101_0000_future") && message.contains("newer"),
        "{message}"
    );
    let conn = Connection::open(path).unwrap();
    assert_eq!(applied(&conn).unwrap(), before);
    assert!(!super::super::table_exists(&conn, "execution_restore_reports").unwrap());
}

#[test]
fn unknown_integer_version_is_rejected_without_bootstrap() {
    let db = WorkDb::open_in_memory().unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("DROP TABLE schema_migrations; INSERT INTO metadata VALUES ('schema_version', '61')")
        .unwrap();
    drop(conn);
    let error = db.init().unwrap_err();
    assert!(format!("{error:#}").contains("newer"));
    let conn = db.connect().unwrap();
    assert!(!super::super::table_exists(&conn, "schema_migrations").unwrap());
    let version: String = conn
        .query_row("SELECT value FROM metadata WHERE key = 'schema_version'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(version, "61");
}

#[test]
fn failed_migration_rolls_back_schema_data_and_ledger_including_bootstrap() {
    for bootstrap in [false, true] {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT); INSERT INTO metadata VALUES ('schema_version', '0'); CREATE TABLE trace (name TEXT)").unwrap();
        if !bootstrap {
            conn.execute_batch(CREATE_LEDGER).unwrap();
        }
        let mut known = independent().into_iter().collect::<Vec<_>>();
        known.push(Migration {
            id: "20261028_1202_failure".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("INSERT INTO trace VALUES ('failure'); CREATE TABLE partial (id INTEGER)")?;
                anyhow::bail!("intentional migration failure")
            },
        });
        {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let error = apply(&tx, &known, bootstrap.then_some(0)).unwrap_err();
            assert!(format!("{error:#}").contains("20261028_1202_failure"));
        }
        assert!(trace(&conn).is_empty());
        for table in ["alpha", "beta", "partial"] {
            assert!(!super::super::table_exists(&conn, table).unwrap());
        }
        if bootstrap {
            assert!(!super::super::table_exists(&conn, "schema_migrations").unwrap());
            let version: String = conn
                .query_row("SELECT value FROM metadata WHERE key = 'schema_version'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(version, "0");
        } else {
            assert!(applied(&conn).unwrap().is_empty());
        }
    }
}

#[test]
fn duplicate_ids_are_rejected_before_any_changes() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
    let mut known = independent();
    known[1].id = known[0].id.clone();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert!(apply(&tx, &known, None).unwrap_err().to_string().contains("duplicate"));
    assert!(trace(&tx).is_empty());
    assert!(applied(&tx).unwrap().is_empty());
}

#[test]
fn historical_ids_preserve_integer_order() {
    let mut known = registry::all();
    known.sort_by(|a, b| a.id.cmp(&b.id));
    let versions: Vec<_> = known.iter().filter_map(|m| m.legacy_version).collect();
    assert_eq!(versions, (1..=60).collect::<Vec<_>>());
}

/// Frozen `00000000_0000_*` ids stay first in version order; named ids follow
/// by the suffix after `YYYYMMDD_HHMM_`, then the full id for a suffix tie.
fn registry_source_sort_key(id: &str) -> (bool, &str, &str) {
    const TIMESTAMP_PREFIX_LEN: usize = "YYYYMMDD_HHMM_".len();
    let is_named = !id.starts_with("00000000_0000_");
    let name = if is_named {
        id.get(TIMESTAMP_PREFIX_LEN..).unwrap_or(id)
    } else {
        id
    };
    (is_named, name, id)
}

#[test]
fn registry_entries_are_sorted_by_name() {
    let ids: Vec<_> = registry::all().into_iter().map(|m| m.id).collect();
    let mut sorted = ids.clone();
    sorted.sort_by(|a, b| registry_source_sort_key(a).cmp(&registry_source_sort_key(b)));
    assert_eq!(
        ids, sorted,
        "schema_migration_registry entries must be in name order so concurrent additions insert at different lines. Keep the frozen 00000000_0000_vNNN_* block first in version order, then insert named entries by the suffix after YYYYMMDD_HHMM_, not at the end of the list."
    );
}

#[test]
fn launch_failure_migration_preserves_started_runs_and_is_applied_once() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    conn.execute_batch(
        "CREATE TABLE work_executions (id TEXT PRIMARY KEY, status TEXT, started_at TEXT);
         INSERT INTO work_executions VALUES ('started', 'failed', '123');",
    )
    .unwrap();
    let migration = registry::all()
        .into_iter()
        .find(|m| m.id == "20261118_0258_execution_launch_failed")
        .unwrap();
    for _ in 0..2 {
        let tx = conn.transaction().unwrap();
        apply(&tx, std::slice::from_ref(&migration), None).unwrap();
        tx.commit().unwrap();
    }
    let row: (String, String, bool) = conn
        .query_row(
            "SELECT status, started_at, launch_failed FROM work_executions WHERE id = 'started'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, ("failed".into(), "123".into(), false));
}

#[test]
fn execution_guardrails_migration_upgrades_older_database_without_backfilling_events() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let product = crate::test_support::create_test_product(&db);
    let task = crate::test_support::create_test_chore_manual(&db, product.id, "Pre-migration chore");
    let pre_existing_exec = crate::test_support::create_ready_chore_execution(&db, &task.id);
    db.mark_execution_orphaned(&pre_existing_exec.id, "historical orphan")
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP TABLE execution_guardrail_events;
             DROP TABLE execution_declared_waits;
             DELETE FROM metadata WHERE key = 'execution_guardrails_since';
             DELETE FROM schema_migrations WHERE id = '20261204_1729_execution_guardrails';",
        )
        .unwrap();
        assert!(!super::super::table_exists(&conn, "execution_declared_waits").unwrap());
        assert!(!super::super::table_exists(&conn, "execution_guardrail_events").unwrap());
    }
    drop(db);

    let upgraded = WorkDb::open(path.clone()).unwrap();
    let since_first = upgraded
        .execution_guardrails_since()
        .unwrap()
        .expect("upgrade must stamp execution_guardrails_since");
    assert!(since_first > 0);
    assert!(
        upgraded
            .list_execution_guardrail_events(&pre_existing_exec.id)
            .unwrap()
            .is_empty(),
        "upgrade must not backfill guardrail events for historical executions"
    );
    assert!(
        upgraded
            .list_durable_waits_for_execution(&pre_existing_exec.id)
            .unwrap()
            .is_empty()
    );
    {
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_exists(&conn, "execution_declared_waits").unwrap());
        assert!(super::super::table_exists(&conn, "execution_guardrail_events").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261204_1729_execution_guardrails'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
    }
    drop(upgraded);

    // Re-opening must preserve the original coverage-start timestamp and apply nothing again.
    let reopened = WorkDb::open(path).unwrap();
    assert_eq!(reopened.execution_guardrails_since().unwrap(), Some(since_first));
    drop(dir);
}

#[test]
fn host_timing_migration_upgrades_older_database_without_backfilling() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP TABLE engine_availability_intervals;
             DROP TABLE host_suspension_brackets;
             DROP TABLE host_clock_samples;
             DROP TABLE engine_host_sessions;
             DELETE FROM metadata WHERE key = 'host_timing_since';
             DELETE FROM schema_migrations WHERE id = '20261206_0408_host_timing';",
        )
        .unwrap();
        assert!(!super::super::table_exists(&conn, "engine_host_sessions").unwrap());
        assert!(!super::super::table_exists(&conn, "host_clock_samples").unwrap());
        assert!(!super::super::table_exists(&conn, "host_suspension_brackets").unwrap());
        assert!(!super::super::table_exists(&conn, "engine_availability_intervals").unwrap());
    }
    drop(db);

    let upgraded = WorkDb::open(path.clone()).unwrap();
    let since_first = upgraded
        .host_timing_since()
        .unwrap()
        .expect("upgrade must stamp host_timing_since");
    assert!(since_first > 0);
    assert!(
        upgraded
            .list_host_clock_samples(
                crate::HostTimingWindowQuery::builder()
                    .host_id("local")
                    .start_wall_unix_ms(0)
                    .end_wall_unix_ms(i64::MAX)
                    .build(),
            )
            .unwrap()
            .is_empty(),
        "upgrade must not backfill host-timing samples"
    );
    {
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_exists(&conn, "engine_host_sessions").unwrap());
        assert!(super::super::table_exists(&conn, "host_clock_samples").unwrap());
        assert!(super::super::table_exists(&conn, "host_suspension_brackets").unwrap());
        assert!(super::super::table_exists(&conn, "engine_availability_intervals").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261206_0408_host_timing'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
    }
    drop(upgraded);

    let reopened = WorkDb::open(path).unwrap();
    assert_eq!(reopened.host_timing_since().unwrap(), Some(since_first));
    drop(dir);
}

#[test]
fn launch_failed_backfill_marks_old_unstarted_progression_failures() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    conn.execute_batch(
        "CREATE TABLE work_executions (
             id TEXT PRIMARY KEY, kind TEXT, status TEXT, started_at TEXT,
             pre_start_failure_count INTEGER NOT NULL DEFAULT 0,
             launch_failed INTEGER NOT NULL DEFAULT 0);
         INSERT INTO work_executions (id, kind, status, started_at, pre_start_failure_count) VALUES
             ('counted', 'progression', 'failed', '5', 1),
             ('unstarted', 'progression', 'failed', NULL, 0),
             ('died', 'progression', 'failed', '5', 0),
             ('other_kind', 'work', 'failed', NULL, 1);",
    )
    .unwrap();
    let migration = registry::all()
        .into_iter()
        .find(|m| m.id == "20261118_1200_backfill_progression_launch_failed")
        .unwrap();
    let tx = conn.transaction().unwrap();
    apply(&tx, std::slice::from_ref(&migration), None).unwrap();
    tx.commit().unwrap();
    let marked: Vec<String> = conn
        .prepare("SELECT id FROM work_executions WHERE launch_failed = 1 ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(marked, vec!["counted", "unstarted"]);
}

#[test]
fn run_turn_timing_migration_upgrades_older_database_without_backfilling() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let product = crate::test_support::create_test_product(&db);
    let task = crate::test_support::create_test_chore_manual(&db, product.id, "Pre-migration turn run");
    let execution = crate::test_support::request_manual_execution(&db, &task.id);
    let (_exec, run) = db
        .start_execution_run(&execution.id, "worker", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE work_runs SET agent_active_ms = 5000 WHERE id = ?1", [&run.id])
            .unwrap();
        conn.execute_batch(
            "DROP TABLE run_turn_timings;
             DROP TABLE run_turn_timing_captures;
             DELETE FROM metadata WHERE key = 'turn_timing_since';
             DELETE FROM schema_migrations WHERE id = '20261210_0025_run_turn_timing';",
        )
        .unwrap();
        assert!(!super::super::table_exists(&conn, "run_turn_timings").unwrap());
        assert!(!super::super::table_exists(&conn, "run_turn_timing_captures").unwrap());
    }
    drop(db);

    let upgraded = WorkDb::open(path.clone()).unwrap();
    let since_first = upgraded
        .turn_timing_since()
        .unwrap()
        .expect("upgrade must stamp turn_timing_since");
    assert!(since_first > 0);
    assert!(
        upgraded.run_turn_timing_capture(&run.id).unwrap().is_none(),
        "upgrade must not backfill turn-timing captures for historical runs"
    );
    assert!(
        upgraded.run_turn_timings(&run.id).unwrap().is_empty(),
        "upgrade must not fabricate turn rows for historical runs"
    );
    {
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_exists(&conn, "run_turn_timing_captures").unwrap());
        assert!(super::super::table_exists(&conn, "run_turn_timings").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261210_0025_run_turn_timing'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
    }
    drop(upgraded);

    let reopened = WorkDb::open(path).unwrap();
    assert_eq!(reopened.turn_timing_since().unwrap(), Some(since_first));
    drop(dir);
}

#[test]
fn coordinator_history_migration_creates_tables_indexes_and_fts_on_upgrade() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP TABLE coordinator_thread_items;
             DROP TABLE coordinator_thread_links;
             DROP TABLE coordinator_thread_products;
             DROP TABLE coordinator_threads;
             DELETE FROM schema_migrations WHERE id = '20261215_0639_coordinator_threads';
             DROP TABLE coordinator_history_fts;
             DROP TABLE coordinator_history_items;
             DROP TABLE coordinator_history_turn_products;
             DROP TABLE coordinator_history_turns;
             DROP TABLE coordinator_history_sessions;
             DELETE FROM schema_migrations WHERE id = '20261215_0403_coordinator_history';",
        )
        .unwrap();
        assert!(!super::super::table_exists(&conn, "coordinator_history_sessions").unwrap());
    }
    drop(db);

    let upgraded = WorkDb::open(path.clone()).unwrap();
    {
        let conn = upgraded.connect().unwrap();
        for table in [
            "coordinator_history_sessions",
            "coordinator_history_turns",
            "coordinator_history_turn_products",
            "coordinator_history_items",
            "coordinator_history_fts",
        ] {
            assert!(
                super::super::table_exists(&conn, table).unwrap(),
                "expected table {table} after upgrade"
            );
        }
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261215_0403_coordinator_history'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
    }
    drop(upgraded);
    drop(dir);
}
