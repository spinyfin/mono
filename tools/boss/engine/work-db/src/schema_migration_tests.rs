use super::super::registry;
use super::*;

fn independent() -> [Migration; 2] {
    [
        Migration {
            id: "20261028_1200_alpha".into(),
            apply: |conn| {
                conn.execute_batch("CREATE TABLE alpha (value TEXT); INSERT INTO trace VALUES ('alpha')")?;
                Ok(())
            },
        },
        Migration {
            id: "20261028_1201_beta".into(),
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
            apply(&tx, &migrations).unwrap();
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
    apply(&tx, &migrations[1..]).unwrap();
    tx.commit().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &migrations).unwrap();
    tx.commit().unwrap();
    assert_eq!(trace(&conn), ["beta", "alpha"]);
}

#[test]
fn unknown_id_refuses_engine_startup_before_applying_pending_migrations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("future.db");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "INSERT INTO schema_migrations VALUES ('20990101_0000_future', 'future');
         DELETE FROM schema_migrations WHERE id = '20261226_1232_run_readable_text_arrived';
         ALTER TABLE work_runs DROP COLUMN readable_text_arrived;",
    )
    .unwrap();
    let before = applied(&conn).unwrap();
    drop(conn);
    drop(db);
    let error = crate::test_support::open_with_cached_schema(path.clone())
        .err()
        .expect("unknown migration must reject startup");
    let message = format!("{error:#}");
    assert!(
        message.contains("20990101_0000_future") && message.contains("newer"),
        "{message}"
    );
    let conn = Connection::open(path).unwrap();
    assert_eq!(applied(&conn).unwrap(), before);
    assert!(!super::super::table_has_column(&conn, "work_runs", "readable_text_arrived").unwrap());
}

#[test]
fn failed_migration_rolls_back_schema_data_and_ledger() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    let mut known = independent().into_iter().collect::<Vec<_>>();
    known.push(Migration {
        id: "20261028_1202_failure".into(),
        apply: |conn| {
            conn.execute_batch("INSERT INTO trace VALUES ('failure'); CREATE TABLE partial (id INTEGER)")?;
            anyhow::bail!("intentional migration failure")
        },
    });
    {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let error = apply(&tx, &known).unwrap_err();
        assert!(format!("{error:#}").contains("20261028_1202_failure"));
    }
    assert!(trace(&conn).is_empty());
    for table in ["alpha", "beta", "partial"] {
        assert!(!super::super::table_exists(&conn, table).unwrap());
    }
    assert!(applied(&conn).unwrap().is_empty());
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
    assert!(apply(&tx, &known).unwrap_err().to_string().contains("duplicate"));
    assert!(trace(&tx).is_empty());
    assert!(applied(&tx).unwrap().is_empty());
}

#[test]
fn historical_ids_preserve_integer_order() {
    let mut known = registry::all();
    known.sort_by(|a, b| a.id.cmp(&b.id));
    let frozen: Vec<_> = known
        .iter()
        .take_while(|m| m.id.starts_with("00000000_0000_"))
        .collect();
    assert_eq!(frozen.len(), 60);
    for (i, migration) in frozen.iter().enumerate() {
        let version = i + 1;
        assert!(
            migration.id.starts_with(&format!("00000000_0000_v{version:03}_")),
            "frozen id {} is not integer version {version}",
            migration.id
        );
    }
    assert!(
        known.get(60).is_none_or(|m| !m.id.starts_with("00000000_0000_")),
        "named-era ids must follow the frozen integer block"
    );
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
    // Squashed ids are listed apart; new entries never go there.
    let ids: Vec<_> = registry::all()
        .into_iter()
        .map(|m| m.id)
        .filter(|id| !registry::SQUASHED.contains(&id.as_str()))
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_by(|a, b| registry_source_sort_key(a).cmp(&registry_source_sort_key(b)));
    assert_eq!(
        ids, sorted,
        "schema_migration_registry entries must be in name order so concurrent additions insert at different lines. Keep the frozen 00000000_0000_vNNN_* block first in version order, then insert named entries by the suffix after YYYYMMDD_HHMM_, not at the end of the list."
    );
}

/// A squashed migration never runs, so only one a supported database is
/// guaranteed to have applied may be squashed.
#[test]
fn squashed_migrations_are_at_or_below_the_floor() {
    for id in registry::SQUASHED {
        assert!(
            super::super::floor::MIGRATION_IDS.contains(id),
            "{id} is newer than the compatibility floor"
        );
    }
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
        apply(&tx, std::slice::from_ref(&migration)).unwrap();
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
fn host_timing_bracket_end_index_upgrades_existing_database() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP INDEX IF EXISTS host_suspension_brackets_host_end_idx;
             DELETE FROM schema_migrations WHERE id = '20261228_1830_host_timing_bracket_end_idx';",
        )
        .unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'host_suspension_brackets_host_end_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!exists);
    }
    drop(db);

    let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
    {
        let conn = upgraded.connect().unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'host_suspension_brackets_host_end_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(exists, "upgrade must create host_suspension_brackets_host_end_idx");
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261228_1830_host_timing_bracket_end_idx'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
    }
    drop(upgraded);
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
    apply(&tx, std::slice::from_ref(&migration)).unwrap();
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
fn coordinator_history_instance_id_backfills_existing_rows_on_upgrade() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DELETE FROM schema_migrations WHERE id = '20261223_1015_coordinator_history_instance_id';
             DROP INDEX IF EXISTS idx_coord_hist_sessions_instance;
             CREATE TABLE coordinator_history_sessions_old (
                 session_id          TEXT PRIMARY KEY,
                 source_kind         TEXT NOT NULL,
                 generation_id       TEXT UNIQUE,
                 provider_session_id TEXT,
                 driver              TEXT NOT NULL,
                 spawn_token         TEXT,
                 start_reason        TEXT,
                 handoff_write_id    TEXT,
                 source_key          TEXT NOT NULL UNIQUE,
                 started_at          INTEGER NOT NULL,
                 ended_at            INTEGER
             );
             INSERT INTO coordinator_history_sessions_old VALUES (
                 'gen:legacy', 'chat_generation', 'legacy', NULL, 'claude', 'tok', NULL, NULL, 'gen:legacy', 1000, NULL
             );
             PRAGMA foreign_keys = OFF;
             DROP TABLE coordinator_history_sessions;
             ALTER TABLE coordinator_history_sessions_old RENAME TO coordinator_history_sessions;
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
        assert!(!super::super::table_has_column(&conn, "coordinator_history_sessions", "instance_id").unwrap());
    }
    drop(db);

    let migrated = crate::test_support::open_with_cached_schema(path).unwrap();
    let conn = migrated.connect().unwrap();
    let instance_id: String = conn
        .query_row(
            "SELECT instance_id FROM coordinator_history_sessions WHERE session_id = 'gen:legacy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(instance_id, "main");
    drop(conn);
    drop(migrated);
    drop(dir);
}
