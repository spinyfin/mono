use super::*;

// The baseline keeps tmux identity nullable for remote detached runs and
// historical local rows. Local workers without complete identity enter startup
// quarantine until proven dead. The spawn token is an exact-match adoption key;
// its partial unique index permits NULL rows but rejects duplicate live claims.
// tmux_hosted is the durable stamp written before every local spawn attempt.
#[path = "schema_baseline.rs"]
mod baseline;

/// Databases older than Boss 1.0.1550 are unsupported. Fresh databases
/// install that released schema and record every id in `floor::MIGRATION_IDS`
/// as applied without running those migrations.
#[path = "schema_floor.rs"]
mod floor;

#[path = "schema_legacy_sql.rs"]
mod legacy_sql;
use legacy_sql::*;
#[path = "schema_cancel_provenance.rs"]
mod cancel_provenance;
#[path = "schema_candidate_closures.rs"]
pub(super) mod candidate_closures;
#[path = "schema_candidate_tasks.rs"]
pub(super) mod candidate_tasks;
#[path = "schema_migrations.rs"]
mod migrations;
#[path = "schema_migration_registry.rs"]
mod registry;
#[path = "schema_coordinator_history.rs"]
pub(super) mod schema_coordinator_history;
#[path = "schema_coordinator_history_import_markers.rs"]
pub(super) mod schema_coordinator_history_import_markers;
#[path = "schema_coordinator_history_instance.rs"]
pub(super) mod schema_coordinator_history_instance;
#[path = "schema_coordinator_threads.rs"]
pub(super) mod schema_coordinator_threads;

fn below_floor_error() -> anyhow::Error {
    anyhow::anyhow!(
        "database is below the compatibility floor: Boss {} ({}); install that release first",
        floor::FLOOR_RELEASE,
        floor::FLOOR_COMMIT
    )
}

fn record_floor_ids(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(migrations::CREATE_LEDGER)?;
    for id in floor::MIGRATION_IDS {
        migrations::record(tx, id)?;
    }
    Ok(())
}

fn check_floor_ids(conn: &Connection) -> Result<()> {
    let applied = migrations::applied(conn)?;
    anyhow::ensure!(
        floor::MIGRATION_IDS.iter().all(|id| applied.contains(*id)),
        "{}; to skip this check, set db_schema_floor_check = false in feature-flags.toml next to the database and restart",
        below_floor_error()
    );
    Ok(())
}

/// Validate an existing database against the compatibility floor.
/// Returns `Ok(true)` if a `schema_migrations` ledger is present (and passed
/// floor-id verification when `enforce_floor_ids` is enabled), `Ok(false)` for
/// an empty database that should install the baseline, or an error when refused.
fn check_floor(conn: &Connection, enforce_floor_ids: bool) -> Result<bool> {
    let has_schema: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite_%')",
        [],
        |row| row.get(0),
    )?;
    if table_exists(conn, "schema_migrations")? {
        if enforce_floor_ids {
            check_floor_ids(conn)?;
        }
        Ok(true)
    } else if has_schema {
        Err(below_floor_error())
    } else {
        Ok(false)
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Inspect an existing database file read-only against the compatibility
    /// floor before opening a writer connection or changing journal mode.
    pub(crate) fn preflight_floor(path: &Path, enforce_floor_ids: bool) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("failed to open work db {} for floor check", path.display()))?;
        conn.busy_timeout(super::SQLITE_BUSY_TIMEOUT)?;
        check_floor(&conn, enforce_floor_ids)?;
        Ok(())
    }

    /// Install the 1.0.1550 baseline on empty databases and record every
    /// floor id as applied, then run only later migrations. Existing
    /// databases must already contain every 1.0.1550 migration id before
    /// any data or schema changes are attempted.
    /// Schema changes and their ledger entries commit atomically.
    pub fn init(&self) -> Result<()> {
        self.init_with_floor_check(true)
    }

    pub(crate) fn init_with_floor_check(&self, enforce_floor_ids: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let baseline_installed = !check_floor(&tx, enforce_floor_ids)?;
        if baseline_installed {
            tx.execute_batch(baseline::SQL)?;
            record_floor_ids(&tx)?;
            // Floor migrations used to insert these rows. Fresh databases
            // record those ids as applied without running them.
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, CAST(strftime('%s','now') AS INTEGER))",
                [review_verdicts::PR_REVIEW_VERDICTS_SINCE_METADATA_KEY],
            )?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, CAST(strftime('%s','now') AS INTEGER))",
                [EXECUTION_GUARDRAILS_SINCE_METADATA_KEY],
            )?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, CAST(strftime('%s','now') AS INTEGER))",
                [HOST_TIMING_SINCE_METADATA_KEY],
            )?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)",
                rusqlite::params![TURN_TIMING_SINCE_METADATA_KEY, now_string()],
            )?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES ('post_start_reset_boundaries', 'true')",
                [],
            )?;
            tx.execute_batch(
                "INSERT OR IGNORE INTO auto_merge_control_epoch(singleton, epoch) VALUES (1, 0);
                 INSERT OR IGNORE INTO merge_intent_audit_cursor VALUES (1, 0);",
            )?;
        }
        // SQLite re-parses every view when a table is altered, dropped or
        // renamed, so a migration that rebuilds a table the candidate views
        // read would fail with "error in view progression_...". Drop them
        // before the migration runner and no registry entry creates them, so no
        // migration ever runs while they exist; they are created below, after
        // migrations, on every open.
        super::progression_candidates::drop_views(&tx)?;
        let known = registry::all();
        migrations::apply(&tx, &known)?;
        super::work_dependencies::cycle::rebuild_members(&tx)?;
        super::post_start_streak::refresh_triggers(&tx)?;
        // Required runtime data, not a historical migration. Capability
        // discovery remains outside DB startup (no processes or network).
        super::host_storage::ensure_local_host(&tx)?;
        // The candidate views interpolate live Rust helpers (stuck-kind SQL,
        // human-hold SQL, wait-reason constants, parking). Recreate them on
        // every open so an existing database evaluates the predicate this
        // binary ships, not the CREATE VIEW text frozen at first migrate.
        super::progression_candidates::migrate_views(&tx)?;
        refresh_query_planner_stats(&tx, baseline_installed)?;
        tx.commit()?;
        Ok(())
    }

    /// The one place per-connection settings live, shared by the engine's
    /// writer connection and every directly attached read/write opener, so a
    /// pragma added here reaches all of them. `set_wal` is true only for the
    /// connection that creates/initialises the database; attaching to an
    /// existing database must not change its journal mode.
    fn configure_connection(conn: &mut Connection, set_wal: bool) -> Result<()> {
        // WAL lets readers and writers coexist (read-side concurrency
        // is unaffected by an in-flight write) and `busy_timeout`
        // turns lock contention into latency rather than an error
        // returned to the caller. `synchronous = NORMAL` is the
        // recommended pairing for WAL — durable across application
        // crashes, only loses commits on OS/power loss, which is fine
        // for engine state we can rebuild.
        conn.busy_timeout(super::SQLITE_BUSY_TIMEOUT)?;
        if set_wal {
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        }
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;\n\
             PRAGMA foreign_keys = ON;",
        )?;
        // Default writes to `BEGIN IMMEDIATE`. With the previous
        // `BEGIN DEFERRED`, two concurrent writers could each open a
        // read-mode transaction, then both try to upgrade to write,
        // and the loser fails with `SQLITE_BUSY_SNAPSHOT` — which the
        // busy-timeout handler does NOT retry. `IMMEDIATE` acquires
        // the write lock up front so the second caller waits inside
        // the busy handler instead of racing.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        super::db_diagnostics::install_update_observer(conn);
        Ok(())
    }

    /// Open the one raw connection a `WorkDb` (and every clone of it) will
    /// ever use, with every per-connection PRAGMA/behavior setting applied
    /// once up front. `WorkDb::connect()` just locks this connection's
    /// mutex — see the docs on `WorkDb::conn`.
    pub(crate) fn open_raw_connection(path: &Path, memory: Option<&InMemoryAnchor>) -> Result<Connection> {
        let mut conn = if let Some(mem) = memory {
            // For in-memory databases, connect via the named shared-cache URI.
            Connection::open_with_flags(
                &mem.uri,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                    | rusqlite::OpenFlags::SQLITE_OPEN_URI,
            )
            .with_context(|| format!("failed to open in-memory db {}", mem.uri))?
        } else {
            Connection::open(path).with_context(|| format!("failed to open work db {}", path.display()))?
        };
        Self::configure_connection(&mut conn, true)?;
        Ok(conn)
    }

    /// Escape hatch: open a brand-new connection to this database instead of
    /// borrowing the shared pooled one. For the rare caller that genuinely
    /// needs an independent connection. Most callers want [`Self::connect`],
    /// not this.
    #[track_caller]
    pub fn connect_new(&self) -> Result<super::db_diagnostics::OwnedConnection> {
        Ok(super::db_diagnostics::OwnedConnection::new_with_scope(
            Self::open_raw_connection(&self.path, self.memory.as_ref())?,
            self.persona_metrics.clone(),
            std::panic::Location::caller(),
            super::db_diagnostics::read_volume::Scope::Query,
        ))
    }

    /// Open an independent connection for a whole-file snapshot (`VACUUM INTO`),
    /// which reads every page by design and must not trigger heavy-read warnings.
    #[track_caller]
    pub fn connect_new_for_snapshot(&self) -> Result<super::db_diagnostics::OwnedConnection> {
        Ok(super::db_diagnostics::OwnedConnection::new_with_scope(
            Self::open_raw_connection(&self.path, self.memory.as_ref())?,
            self.persona_metrics.clone(),
            std::panic::Location::caller(),
            super::db_diagnostics::read_volume::Scope::WholeFile,
        ))
    }

    /// Inspect an existing database without migrations, journal-mode changes,
    /// or any ability to write. CLI inspection must never run engine startup.
    pub fn open_read_only(path: PathBuf) -> Result<Self> {
        let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening existing database {} for inspection", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_millis(250))?;
        super::db_diagnostics::install_read_observer(&conn);
        Ok(Self {
            ingress_writer: Default::default(),
            pr_state_checker: Arc::new(GhPrStateChecker),
            review_pool_size: boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
            design_plan_completion_gate: true,
            path,
            memory: None,
            conn: Arc::new(Mutex::new(conn)),
            engine_rebase_holds: Arc::default(),
            ci_continuation_diagnostics: Arc::default(),
            event_bus: Arc::new(EventBus::new()),
            dispatch_events: super::default_dispatch_events(),
            persona_metrics: super::personas::new_metrics_registry(),
            engine_build_identity: None,
            token_generator: super::default_token_generator(),
            usage_generation: Default::default(),
        })
    }

    /// Observe commits from any other connection without a writer lock.
    pub fn read_data_version(&self) -> Result<i64> {
        Ok(self.connect()?.query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// Independent WAL reader for bulk inspection. In-memory test databases
    /// keep their anchor; production file databases never share the writer mutex.
    ///
    /// Uses the shared connection's busy timeout. WAL recovery or a
    /// RESTART/TRUNCATE checkpoint can busy a reader, and the inspection
    /// opener's 250 ms is shorter than a heartbeat tick.
    pub fn reader(&self) -> Result<Self> {
        if self.memory.is_some() {
            return Ok(self.clone());
        }
        let reader = Self::open_read_only(self.path.clone())?;
        reader.connect()?.busy_timeout(super::SQLITE_BUSY_TIMEOUT)?;
        Ok(reader)
    }

    /// Attach a CLI command to initialized state. Only engine startup runs
    /// migrations; even a mutating CLI command must not replay them per call.
    pub fn open_existing(path: PathBuf) -> Result<Self> {
        let mut conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .with_context(|| format!("opening existing database {}", path.display()))?;
        Self::configure_connection(&mut conn, false)?;
        Ok(Self {
            ingress_writer: Default::default(),
            pr_state_checker: Arc::new(GhPrStateChecker),
            review_pool_size: boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
            design_plan_completion_gate: true,
            path,
            memory: None,
            conn: Arc::new(Mutex::new(conn)),
            engine_rebase_holds: Arc::default(),
            ci_continuation_diagnostics: Arc::default(),
            event_bus: Arc::new(EventBus::new()),
            dispatch_events: super::default_dispatch_events(),
            persona_metrics: super::personas::new_metrics_registry(),
            engine_build_identity: None,
            token_generator: super::default_token_generator(),
            usage_generation: Default::default(),
        })
    }

    /// Give an admitted frontend query its own connection, preserving the
    /// shared WorkDb write semantics and event bus. Board reads use reader();
    /// read-only snapshots on any connection must explicitly use Deferred.
    /// The WorkDb boundary macro rejects implicit transactions in every instrumented method
    /// at compile time so reads cannot silently inherit the writer default.
    pub fn query_connection(&self) -> Result<Self> {
        if self.memory.is_some() {
            return Ok(self.clone());
        }
        let connection = Self::open_existing(self.path.clone())?;
        let mut result = self.clone();
        result.conn = connection.conn;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view_count(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'view' AND name LIKE 'progression_%'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn record_view_count_probe(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE view_probe AS SELECT count(*) AS n FROM sqlite_master
             WHERE type = 'view' AND name LIKE 'progression_%'",
        )?;
        Ok(())
    }

    /// The candidate views must not exist while any registered migration runs,
    /// so a later migration may rebuild a table they read. A probe registered
    /// right after the shipped views entry observes the state mid-sequence.
    #[test]
    fn candidate_views_do_not_exist_while_migrations_run() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(baseline::SQL).unwrap();
        let tx = conn.transaction().unwrap();
        record_floor_ids(&tx).unwrap();
        let mut known = registry::all();
        let after_views = format!("{}~probe", crate::progression_candidates::VIEWS_MIGRATION_ID);
        known.push(migrations::Migration {
            id: after_views,
            apply: record_view_count_probe,
        });
        migrations::apply(&tx, &known).unwrap();
        let seen: i64 = tx.query_row("SELECT n FROM view_probe", [], |row| row.get(0)).unwrap();
        assert_eq!(seen, 0, "a migration ran while progression_* views existed");
        assert_eq!(view_count(&tx), 0, "no registry entry may create the views");

        let db = WorkDb::open_in_memory().unwrap();
        assert!(view_count(&db.connect().unwrap()) > 0, "init recreates the views");
    }

    /// Independent connections must not queue on a lock shared by the whole
    /// process. The bundled build gets that from the `libsqlite3-sys`
    /// annotation in MODULE.bazel; this fails if an upgrade drops an option.
    #[test]
    fn sqlite_build_has_no_process_wide_page_cache_lock() {
        let conn = Connection::open_in_memory().unwrap();
        let options: Vec<String> = conn
            .prepare("PRAGMA compile_options")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let has = |option: &str| options.iter().any(|found| found == option);
        assert!(
            !has("ENABLE_MEMORY_MANAGEMENT"),
            "every connection shares one page cache and its mutex: {options:?}"
        );
        assert!(
            has("DISABLE_PAGECACHE_OVERFLOW_STATS"),
            "page allocation takes the status-counter mutex: {options:?}"
        );
        assert!(
            has("DEFAULT_MEMSTATUS=0"),
            "every allocation takes the memory-accounting mutex: {options:?}"
        );
    }

    #[test]
    fn usage_migration_distinguishes_unknown_from_recorded_zero() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE work_runs(id TEXT, input_tokens INTEGER);
            INSERT INTO work_runs VALUES ('missing', NULL), ('zero', 0), ('measured', 12)",
        )
        .unwrap();
        let migration = registry::all()
            .into_iter()
            .find(|migration| migration.id == "20261120_1630_run_usage_unavailable")
            .unwrap();
        (migration.apply)(&conn).unwrap();
        let rows: Vec<(String, Option<i64>, Option<String>)> = conn
            .prepare("SELECT id, input_tokens, usage_unavailable FROM work_runs ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("measured".into(), Some(12), None),
                ("missing".into(), None, Some("No provider token usage observed".into())),
                ("zero".into(), Some(0), None),
            ]
        );
    }

    #[test]
    fn fresh_database_produces_current_schema() {
        let db = WorkDb::open_in_memory().unwrap();
        let conn = db.connect().unwrap();

        assert_all_migrations_applied(&conn);

        let dropped_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
                   AND (name LIKE 'boothby_%' OR name = 'magic_wand_dispatches')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            dropped_tables, 0,
            "the Boothby and magic-wand tables are dropped by migration"
        );

        let dispatch_failed_reason_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('tasks') WHERE name = 'dispatch_failed_reason'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            dispatch_failed_reason_columns, 1,
            "expected tasks.dispatch_failed_reason in the baseline"
        );

        let local_host_exists: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM hosts WHERE id = 'local')", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            local_host_exists,
            "expected ensure_local_host to have seeded the local host row"
        );

        let worker_proposals_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'worker_proposals')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            worker_proposals_exists,
            "expected worker_proposals table in the baseline"
        );

        let members_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'pr_review_batch_members'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            members_sql.contains("agy_reviewer"),
            "fresh schema must allow agy_reviewer members: {members_sql}"
        );

        let work_attachments_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'work_attachments')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            work_attachments_exists,
            "expected work_attachments table in the baseline"
        );

        let pr_review_verdicts_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pr_review_verdicts')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            pr_review_verdicts_exists,
            "expected pr_review_verdicts table in the baseline"
        );

        let pr_review_batches_exist: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('pr_review_batches', 'pr_review_batch_members')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            pr_review_batches_exist, 2,
            "expected both review-batch tables in the baseline"
        );

        let verdict_batch_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('pr_review_verdicts')
                 WHERE name IN ('batch_id', 'proposal_id')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            verdict_batch_columns, 2,
            "expected pr_review_verdicts.batch_id and proposal_id in the baseline"
        );

        let verdicts_since_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
                rusqlite::params![super::super::review_verdicts::PR_REVIEW_VERDICTS_SINCE_METADATA_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            verdicts_since_exists,
            "expected pr_review_verdicts_since metadata stamp in the baseline"
        );

        let guardrail_tables_exist: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('execution_declared_waits', 'execution_guardrail_events')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            guardrail_tables_exist, 2,
            "expected execution_declared_waits and execution_guardrail_events tables on fresh DB"
        );

        let guardrail_since_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
                rusqlite::params![super::super::execution_guardrails::EXECUTION_GUARDRAILS_SINCE_METADATA_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            guardrail_since_exists,
            "expected execution_guardrails_since metadata stamp on fresh DB"
        );

        let guardrail_one_active_idx: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'execution_declared_waits_one_active_per_exec_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            guardrail_one_active_idx,
            "expected partial unique index enforcing at most one active wait per execution"
        );

        let host_timing_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN (
                     'engine_host_sessions',
                     'host_clock_samples',
                     'host_suspension_brackets',
                     'engine_availability_intervals'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            host_timing_tables, 4,
            "expected host-timing session, sample, bracket, and availability tables on fresh DB"
        );

        let host_timing_since_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
                rusqlite::params![super::super::host_timing::HOST_TIMING_SINCE_METADATA_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            host_timing_since_exists,
            "expected host_timing_since metadata stamp on fresh DB"
        );

        let host_timing_live_idx: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'engine_host_sessions_one_live_per_host_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            host_timing_live_idx,
            "expected partial unique index enforcing at most one live engine host session per host"
        );

        let host_timing_previous_session_idx: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'engine_availability_intervals_previous_session_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            host_timing_previous_session_idx,
            "expected unique index preventing a second availability interval for one previous session"
        );

        let host_timing_bracket_end_idx: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'host_suspension_brackets_host_end_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            host_timing_bracket_end_idx,
            "expected host_suspension_brackets index on (host_id, window_end_wall_unix_ms)"
        );

        let turn_timing_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN (
                     'run_turn_timing_captures',
                     'run_turn_timings'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            turn_timing_tables, 2,
            "expected turn-timing capture and turn tables on fresh DB"
        );

        let turn_timing_since_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
                rusqlite::params![super::super::turn_timing::TURN_TIMING_SINCE_METADATA_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            turn_timing_since_exists,
            "expected turn_timing_since metadata stamp on fresh DB"
        );

        assert!(
            table_exists(&conn, "route_decisions").unwrap(),
            "expected route_decisions table on fresh DB"
        );
        for idx in [
            "idx_route_decisions_execution_id",
            "idx_route_decisions_decided_at",
            "idx_route_decisions_snapshot_retention",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                    [idx],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "expected {idx} index on fresh DB");
        }

        let run_cost_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_runs')
                 WHERE name IN (
                     'model',
                     'output_tokens',
                     'input_tokens',
                     'cache_creation_tokens',
                     'cache_read_tokens',
                     'cache_creation_5m_tokens',
                     'cache_creation_1h_tokens',
                     'rounds',
                     'agent_active_ms'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run_cost_columns, 9, "expected all per-run cost columns");

        let tmux_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_runs')
                 WHERE name IN (
                     'tmux_server_label',
                     'tmux_session_name',
                     'tmux_spawn_token',
                     'tmux_spawn_state',
                     'tmux_pane_pid'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tmux_columns, 5, "expected all per-run tmux columns");

        let pane_observation_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_runs')
                 WHERE name IN (
                     'tmux_observed_pane_dead',
                     'tmux_observed_pane_dead_status',
                     'tmux_observed_session_name',
                     'tmux_pane_observation'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            pane_observation_columns, 4,
            "expected token-verified pane_dead observation columns",
        );

        let liveness_anchor: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_runs')
                 WHERE name = 'liveness_anchor_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(liveness_anchor, 1, "expected work_runs.liveness_anchor_at");

        let semantic_progress_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_runs')
                 WHERE name IN ('semantic_progress_at', 'semantic_tool_condition')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            semantic_progress_columns, 2,
            "expected per-run semantic progress columns",
        );

        let semantic_turn_column: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_runs')
                 WHERE name = 'semantic_turn_condition'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            semantic_turn_column, 1,
            "expected work_runs.semantic_turn_condition (schema 50)",
        );

        let tmux_token_index_exists: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'work_runs_tmux_spawn_token_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(tmux_token_index_exists, "expected unique tmux token index");

        let executions_item_index: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'work_executions_item_kind_status_finished_idx'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            executions_item_index,
            "expected work_executions(work_item_id, kind, status, finished_at) index"
        );

        let has_planner_stats: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            has_planner_stats,
            "expected ANALYZE to populate sqlite_stat1 on a fresh database"
        );
    }

    #[test]
    fn fresh_writer_connection_reloads_planner_stats_after_tiny_table_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("fresh.db")).unwrap();
        let conn = db.connect().unwrap();
        let tiny_stats: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_stat1
                 WHERE CAST(substr(stat, 1, instr(stat || ' ', ' ') - 1) AS INTEGER) < 8",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tiny_stats, 0, "tiny-table stats must be removed on a fresh database");

        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT t.id FROM tasks t WHERE t.id = 'task_probe' AND EXISTS (
                     SELECT 1 FROM work_attention_items wa WHERE wa.status = 'open'
                       AND (wa.work_item_id = t.id
                            OR wa.execution_id IN (SELECT wx.id FROM work_executions wx WHERE wx.work_item_id = t.id)))",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN wa")),
            "original writer connection must reload stats after deleting tiny-table estimates: {plan:#?}"
        );
    }
}

/// Whether `table` currently has a column named `column`. Used by the
/// idempotent schema-46 migration in `init` and by migration tests.
pub(crate) fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Populate `sqlite_stat1` when it is missing, otherwise let SQLite refresh
/// stale stats. Cold `fetch_badge_histories` / `fetch_current_heads` otherwise
/// plan `work_executions` as `status=?` on the ready index.
fn refresh_query_planner_stats(conn: &Connection, baseline_installed: bool) -> Result<()> {
    let has_stats: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
        [],
        |row| row.get(0),
    )?;
    if has_stats {
        conn.execute_batch("PRAGMA optimize")?;
    } else {
        conn.execute_batch("ANALYZE")?;
        if baseline_installed {
            // Fresh databases only contain startup seed rows. ANALYZE then
            // records 0–1 row table stats, and later range deletes (the board
            // change journal) and joins plan as table scans once those tables
            // grow. Drop tiny-table stats so the planner uses defaults until a
            // later ANALYZE sees real data. schema_migrations still keeps its
            // hundreds of floor ids.
            conn.execute(
                "DELETE FROM sqlite_stat1
                 WHERE CAST(substr(stat, 1, instr(stat || ' ', ' ') - 1) AS INTEGER) < 8",
                [],
            )?;
            // `ANALYZE` loaded the just-computed estimates into this
            // connection; reload after the delete so the writer connection
            // that created the database stops using the discarded estimates.
            conn.execute_batch("ANALYZE sqlite_schema")?;
        }
    }
    Ok(())
}

pub fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

#[cfg(test)]
pub(crate) fn assert_all_migrations_applied(conn: &Connection) {
    let expected = registry::all().into_iter().map(|m| m.id).collect();
    assert_eq!(migrations::applied(conn).unwrap(), expected);
    let legacy: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = 'schema_version')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!legacy, "the integer marker must be retired after bootstrap");
    let missing_stamps: i64 = conn
        .query_row(
            "SELECT count(*) FROM schema_migrations WHERE applied_at = ''",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(missing_stamps, 0);
}

#[cfg(test)]
mod floor_tests {
    use super::*;

    type SchemaObject = (String, String, String, Option<String>);

    fn capture(conn: &Connection) -> Vec<SchemaObject> {
        conn.prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master
             WHERE name NOT LIKE 'sqlite_stat%'
             ORDER BY type, name",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn normalize(objects: Vec<SchemaObject>) -> Vec<SchemaObject> {
        objects
            .into_iter()
            .map(|(kind, name, table, sql)| {
                (
                    kind,
                    name,
                    table,
                    sql.map(|sql| sql.split_whitespace().collect::<Vec<_>>().join(" ")),
                )
            })
            .collect()
    }

    /// This immutable golden was captured from the Boss 1.0.1550 released
    /// chain (1ac2bb0c), never from the baseline SQL under test. It includes
    /// NULL SQL autoindexes and complete table DDL (column order, defaults,
    /// FKs, CHECK/UNIQUE constraints), explicit indexes, and triggers.
    #[test]
    fn baseline_matches_released_chain_golden() {
        let expected: Vec<SchemaObject> = RELEASED_SCHEMA
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Test the floor itself, independently of future post-floor migrations.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(baseline::SQL).unwrap();
        assert_eq!(normalize(capture(&conn)), normalize(expected));
    }

    #[test]
    fn floor_ids_are_registered() {
        let known: std::collections::BTreeSet<_> = registry::all().into_iter().map(|m| m.id).collect();
        for id in floor::MIGRATION_IDS {
            assert!(known.contains(*id), "{id} is a floor id but is not in the registry");
        }
    }

    fn assert_refused_unchanged(path: &std::path::Path, before_bytes: &[u8]) {
        let error = crate::test_support::open_with_cached_schema(path.to_path_buf())
            .err()
            .expect("unsupported database must fail");
        let message = format!("{error:#}");
        assert!(
            message.contains(floor::FLOOR_RELEASE) && message.contains("install that release first"),
            "{message}"
        );
        let after_bytes = std::fs::read(path).unwrap();
        assert_eq!(after_bytes, before_bytes, "refused database file must be unchanged");
    }

    #[test]
    fn below_floor_databases_without_a_ledger_are_rejected_without_changes() {
        for version in [None, Some("0"), Some("32"), Some("60"), Some("invalid")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("legacy.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
                .unwrap();
            if let Some(version) = version {
                conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
                    .unwrap();
                conn.execute("INSERT INTO metadata VALUES ('schema_version', ?1)", [version])
                    .unwrap();
            }
            drop(conn);
            let before_bytes = std::fs::read(&path).unwrap();
            assert_refused_unchanged(&path, &before_bytes);
        }
    }

    #[test]
    fn below_floor_ledgers_missing_a_floor_id_are_rejected_without_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.db");
        copy_floor_schema(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
            .unwrap();
        conn.execute(
            "DELETE FROM schema_migrations WHERE id = ?1",
            [floor::MIGRATION_IDS[floor::MIGRATION_IDS.len() - 1]],
        )
        .unwrap();
        drop(conn);
        let before_bytes = std::fs::read(&path).unwrap();
        assert_refused_unchanged(&path, &before_bytes);

        let empty = dir.path().join("empty-ledger.db");
        let conn = Connection::open(&empty).unwrap();
        conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
            .unwrap();
        conn.execute_batch(migrations::CREATE_LEDGER).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (id, applied_at) VALUES ('20990101_0000_not_a_floor', 'x')",
            [],
        )
        .unwrap();
        drop(conn);
        let before_bytes = std::fs::read(&empty).unwrap();
        assert_refused_unchanged(&empty, &before_bytes);
    }

    #[test]
    fn floor_check_flag_gates_missing_id_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial-flag.db");
        copy_floor_schema(&path);
        let missing_id = floor::MIGRATION_IDS[floor::MIGRATION_IDS.len() - 1];
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
            .unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [missing_id])
            .unwrap();
        drop(conn);

        let before_bytes = std::fs::read(&path).unwrap();
        let err = WorkDb::open_with_floor_check(path.clone(), true)
            .err()
            .expect("flag on must refuse database missing a floor id");
        assert!(format!("{err:#}").contains(floor::FLOOR_RELEASE), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), before_bytes);

        let db =
            WorkDb::open_with_floor_check(path.clone(), false).expect("flag off must allow pending migrations to run");
        let conn = db.connect().unwrap();
        assert_all_migrations_applied(&conn);
        let value: String = conn
            .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "keep me");
    }

    #[test]
    fn ledgerless_database_stays_refused_when_floor_check_flag_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-ledger-flag-off.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
            .unwrap();
        drop(conn);

        let before_bytes = std::fs::read(&path).unwrap();
        let err = WorkDb::open_with_floor_check(path.clone(), false)
            .err()
            .expect("ledgerless database must stay refused even when flag is off");
        assert!(format!("{err:#}").contains(floor::FLOOR_RELEASE), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), before_bytes);
    }

    #[test]
    fn supported_databases_apply_post_floor_migrations_without_losing_data() {
        // Expected schema comes from a freshly created database: the floor
        // baseline plus every registered migration, applied in registry order.
        // The sentinel table is only a data-preservation marker.
        let expected_db = WorkDb::open_in_memory().unwrap();
        let expected_conn = expected_db.connect().unwrap();
        expected_conn
            .execute_batch("CREATE TABLE sentinel (value TEXT)")
            .unwrap();
        let expected = capture(&expected_conn);
        drop(expected_conn);
        drop(expected_db);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("supported.db");
        copy_floor_schema(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO metadata VALUES (?1, '1700000000')",
            [review_verdicts::PR_REVIEW_VERDICTS_SINCE_METADATA_KEY],
        )
        .unwrap();
        conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
            .unwrap();
        drop(conn);
        for _ in 0..2 {
            let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
            let conn = db.connect().unwrap();
            assert_eq!(
                capture(&conn),
                expected,
                "upgrading from the 1.0.1550 floor must match a freshly created database"
            );
            assert_all_migrations_applied(&conn);
            let stamp: String = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    [review_verdicts::PR_REVIEW_VERDICTS_SINCE_METADATA_KEY],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stamp, "1700000000");
            let value: String = conn
                .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, "keep me");
        }
    }

    fn copy_floor_schema(path: &std::path::Path) {
        static TEMPLATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = TEMPLATE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let conn = Connection::open(dir.path().join("floor.db")).unwrap();
            seed_released_schema(&conn);
            conn.execute_batch(migrations::CREATE_LEDGER).unwrap();
            for id in floor::MIGRATION_IDS {
                migrations::record(&conn, id).unwrap();
            }
            drop(conn);
            dir
        });
        std::fs::copy(dir.path().join("floor.db"), path).unwrap();
    }

    fn seed_released_schema(conn: &Connection) {
        let mut objects: Vec<SchemaObject> = RELEASED_SCHEMA
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        objects.sort_by_key(|row| if row.0 == "table" { 0 } else { 1 });
        for (_, name, _, sql) in objects {
            // sqlite_sequence is reserved; AUTOINCREMENT tables create it.
            // FTS5 shadow tables are created by CREATE VIRTUAL TABLE.
            if name == "sqlite_sequence" || name.starts_with("coordinator_history_fts_") {
                continue;
            }
            if let Some(sql) = sql {
                conn.execute_batch(&sql).unwrap();
            }
        }
    }

    // Captured from the 1.0.1550 released chain (1ac2bb0c), never from baseline::SQL.
    const RELEASED_SCHEMA: &str = r###"["index","answer_agent_runs_by_comment","answer_agent_runs","CREATE INDEX answer_agent_runs_by_comment\n             ON answer_agent_runs(comment_id, created_at)"]
["index","answer_agent_runs_by_execution","answer_agent_runs","CREATE INDEX answer_agent_runs_by_execution ON answer_agent_runs(execution_id)"]
["index","attention_groups_grouping_key_idx","attention_groups","CREATE UNIQUE INDEX attention_groups_grouping_key_idx\n             ON attention_groups(grouping_key, generation)"]
["index","attention_groups_product_short_id_idx","attention_groups","CREATE UNIQUE INDEX attention_groups_product_short_id_idx\n             ON attention_groups(product_id, short_id)\n             WHERE short_id IS NOT NULL"]
["index","attention_groups_product_state_idx","attention_groups","CREATE INDEX attention_groups_product_state_idx\n             ON attention_groups(product_id, state, created_at)"]
["index","attention_merges_canonical_idx","attention_merges","CREATE INDEX attention_merges_canonical_idx\n             ON attention_merges(canonical_attention_id, created_at)\n             WHERE canonical_attention_id IS NOT NULL"]
["index","attention_merges_pair_uq","attention_merges","CREATE UNIQUE INDEX attention_merges_pair_uq\n             ON attention_merges(canonical_attention_id, duplicate_attention_id)\n             WHERE duplicate_attention_id IS NOT NULL"]
["index","attention_merges_work_item_idx","attention_merges","CREATE INDEX attention_merges_work_item_idx\n             ON attention_merges(canonical_work_item_id, created_at)\n             WHERE canonical_work_item_id IS NOT NULL"]
["index","attentions_group_idx","attentions","CREATE INDEX attentions_group_idx\n             ON attentions(group_id, ordinal)"]
["index","auto_merge_controls_active_scope","auto_merge_controls","CREATE UNIQUE INDEX auto_merge_controls_active_scope\n    ON auto_merge_controls(scope_kind, scope_key) WHERE active = 1"]
["index","auto_merge_controls_by_scope","auto_merge_controls","CREATE INDEX auto_merge_controls_by_scope\n    ON auto_merge_controls(scope_kind, scope_key, generation)"]
["index","auto_merge_current_active","auto_merge_current","CREATE INDEX auto_merge_current_active\n    ON auto_merge_current(work_item_id, evidence_generation)\n    WHERE status IN ('proposed', 'accepted', 'armed')"]
["index","auto_merge_current_by_decision","auto_merge_current","CREATE INDEX auto_merge_current_by_decision\n    ON auto_merge_current(decision_id)"]
["index","auto_merge_decisions_by_item","auto_merge_decisions","CREATE INDEX auto_merge_decisions_by_item\n    ON auto_merge_decisions(work_item_id, assessed_at)"]
["index","auto_merge_decisions_by_pr","auto_merge_decisions","CREATE INDEX auto_merge_decisions_by_pr\n    ON auto_merge_decisions(pr_url, assessed_at)"]
["index","auto_merge_decisions_dedup","auto_merge_decisions","CREATE UNIQUE INDEX auto_merge_decisions_dedup\n    ON auto_merge_decisions(pr_url, head_sha, policy_digest, evidence_generation)"]
["index","auto_merge_lifecycle_by_decision","auto_merge_decision_lifecycle","CREATE INDEX auto_merge_lifecycle_by_decision\n    ON auto_merge_decision_lifecycle(decision_id, id)"]
["index","automation_dedup_suppressions_by_automation_idx","automation_dedup_suppressions","CREATE INDEX automation_dedup_suppressions_by_automation_idx\n             ON automation_dedup_suppressions(automation_id, created_at)"]
["index","automation_runs_by_automation_idx","automation_runs","CREATE INDEX automation_runs_by_automation_idx\n             ON automation_runs(automation_id, scheduled_for)"]
["index","automations_due_idx","automations","CREATE INDEX automations_due_idx\n             ON automations(enabled, next_due_at)"]
["index","automations_product_short_id_idx","automations","CREATE UNIQUE INDEX automations_product_short_id_idx\n             ON automations(product_id, short_id) WHERE short_id IS NOT NULL"]
["index","boothby_actions_by_pass","boothby_actions","CREATE UNIQUE INDEX boothby_actions_by_pass\n             ON boothby_actions(pass_id, seq)"]
["index","boothby_actions_by_target","boothby_actions","CREATE INDEX boothby_actions_by_target\n             ON boothby_actions(target_kind, target_id)"]
["index","boothby_findings_status_idx","boothby_findings","CREATE INDEX boothby_findings_status_idx\n             ON boothby_findings(status, last_seen DESC)"]
["index","boothby_passes_single_open_idx","boothby_passes","CREATE UNIQUE INDEX boothby_passes_single_open_idx\n             ON boothby_passes((1))\n             WHERE finished_at IS NULL"]
["index","boothby_passes_started_idx","boothby_passes","CREATE INDEX boothby_passes_started_idx\n             ON boothby_passes(started_at DESC)"]
["index","candidate_origins_work_item","candidate_origins","CREATE INDEX candidate_origins_work_item ON candidate_origins(work_item_id)"]
["index","candidate_reviews_pending","candidate_reviews","CREATE INDEX candidate_reviews_pending\n             ON candidate_reviews(candidate_id) WHERE verdict IS NULL"]
["index","candidate_tasks_product_state","candidate_tasks","CREATE INDEX candidate_tasks_product_state ON candidate_tasks(product_id, state, rejected_at)"]
["index","ci_remediations_product_idx","ci_remediations","CREATE INDEX ci_remediations_product_idx\n             ON ci_remediations(product_id)"]
["index","ci_remediations_revision_task_idx","ci_remediations","CREATE INDEX ci_remediations_revision_task_idx\n             ON ci_remediations(revision_task_id)"]
["index","ci_remediations_status_idx","ci_remediations","CREATE INDEX ci_remediations_status_idx\n             ON ci_remediations(status)"]
["index","ci_remediations_work_item_idx","ci_remediations","CREATE INDEX ci_remediations_work_item_idx\n             ON ci_remediations(work_item_id)"]
["index","ci_repair_outcomes_item_head","ci_repair_outcomes","CREATE INDEX ci_repair_outcomes_item_head\n            ON ci_repair_outcomes (work_item_id, repair_head)"]
["index","comment_thread_entries_by_comment","comment_thread_entries","CREATE INDEX comment_thread_entries_by_comment\n             ON comment_thread_entries(comment_id, created_at)"]
["index","conflict_resolutions_product_idx","conflict_resolutions","CREATE INDEX conflict_resolutions_product_idx\n             ON conflict_resolutions(product_id)"]
["index","conflict_resolutions_status_idx","conflict_resolutions","CREATE INDEX conflict_resolutions_status_idx\n             ON conflict_resolutions(status)"]
["index","conflict_resolutions_work_item_idx","conflict_resolutions","CREATE INDEX conflict_resolutions_work_item_idx\n             ON conflict_resolutions(work_item_id)"]
["index","coordinator_thread_notice_items","coordinator_history_items","CREATE INDEX coordinator_thread_notice_items ON coordinator_history_items(item_id) WHERE item_kind='notice'"]
["index","coordinator_thread_notices_pending","coordinator_thread_notices","CREATE INDEX coordinator_thread_notices_pending ON coordinator_thread_notices(created_at)\n            WHERE item_uid IS NULL"]
["index","coordinator_usage_facts_session_bucket_idx","coordinator_usage_facts","CREATE INDEX coordinator_usage_facts_session_bucket_idx\n             ON coordinator_usage_facts(session_id, bucket_start_epoch_s, model_key)"]
["index","coordinator_usage_slices_active_idx","coordinator_usage_slices","CREATE INDEX coordinator_usage_slices_active_idx\n             ON coordinator_usage_slices(session_id) WHERE status = 'active'"]
["index","coordinator_usage_slices_bucket_idx","coordinator_usage_slices","CREATE INDEX coordinator_usage_slices_bucket_idx\n             ON coordinator_usage_slices(bucket_start_epoch_s)"]
["index","coordinator_usage_slices_spawn_token_idx","coordinator_usage_slices","CREATE INDEX coordinator_usage_slices_spawn_token_idx\n             ON coordinator_usage_slices(spawn_token) WHERE spawn_token IS NOT NULL"]
["index","critical_requests_pending","critical_requests","CREATE INDEX critical_requests_pending ON critical_requests(expires_at) WHERE resolved_at IS NULL"]
["index","deferred_scope_owner_decisions_by_origin","deferred_scope_owner_decisions","CREATE INDEX deferred_scope_owner_decisions_by_origin\n            ON deferred_scope_owner_decisions(origin_task_id, owner_choice)"]
["index","deferred_scope_reviews_pending","deferred_scope_reviews","CREATE INDEX deferred_scope_reviews_pending ON deferred_scope_reviews(task_id) WHERE verdict IS NULL"]
["index","dispatch_start_failures_execution","dispatch_start_failures","CREATE INDEX dispatch_start_failures_execution ON dispatch_start_failures(execution_id)"]
["index","effort_escalations_product_idx","effort_escalations","CREATE INDEX effort_escalations_product_idx\n             ON effort_escalations(product_id, created_at)"]
["index","effort_escalations_work_item_idx","effort_escalations","CREATE INDEX effort_escalations_work_item_idx\n             ON effort_escalations(work_item_id)"]
["index","engine_availability_intervals_host_window_idx","engine_availability_intervals","CREATE INDEX engine_availability_intervals_host_window_idx\n            ON engine_availability_intervals(host_id, window_start_wall_unix_ms, window_end_wall_unix_ms)"]
["index","engine_availability_intervals_previous_session_idx","engine_availability_intervals","CREATE UNIQUE INDEX engine_availability_intervals_previous_session_idx\n            ON engine_availability_intervals(previous_session_id)\n            WHERE previous_session_id IS NOT NULL"]
["index","engine_host_sessions_host_seq_idx","engine_host_sessions","CREATE INDEX engine_host_sessions_host_seq_idx\n            ON engine_host_sessions(host_id, session_seq DESC)"]
["index","engine_host_sessions_host_started_idx","engine_host_sessions","CREATE INDEX engine_host_sessions_host_started_idx\n            ON engine_host_sessions(host_id, started_at_wall_unix_ms)"]
["index","engine_host_sessions_one_live_per_host_idx","engine_host_sessions","CREATE UNIQUE INDEX engine_host_sessions_one_live_per_host_idx\n            ON engine_host_sessions(host_id)\n            WHERE exit_kind = 'live'"]
["index","execution_bookmarks_archive_cleanup_idx","execution_bookmarks","CREATE INDEX execution_bookmarks_archive_cleanup_idx\n        ON execution_bookmarks(execution_id)\n        WHERE archive_cleanup_pending = 1"]
["index","execution_bookmarks_recovered_from_idx","execution_bookmarks","CREATE INDEX execution_bookmarks_recovered_from_idx\n        ON execution_bookmarks(execution_id, recovered_from)\n        WHERE recovered_from IS NOT NULL"]
["index","execution_declared_waits_active_expiry_idx","execution_declared_waits","CREATE INDEX execution_declared_waits_active_expiry_idx\n            ON execution_declared_waits(state, expires_at)\n            WHERE state = 'active'"]
["index","execution_declared_waits_execution_state_idx","execution_declared_waits","CREATE INDEX execution_declared_waits_execution_state_idx\n            ON execution_declared_waits(execution_id, state, generation)"]
["index","execution_declared_waits_one_active_per_exec_idx","execution_declared_waits","CREATE UNIQUE INDEX execution_declared_waits_one_active_per_exec_idx\n            ON execution_declared_waits(execution_id)\n            WHERE state = 'active'"]
["index","execution_driver_decisions_work_item_idx","execution_driver_decisions","CREATE INDEX execution_driver_decisions_work_item_idx\n             ON execution_driver_decisions(work_item_id)"]
["index","execution_guardrail_events_execution_kind_idx","execution_guardrail_events","CREATE INDEX execution_guardrail_events_execution_kind_idx\n            ON execution_guardrail_events(execution_id, event_kind)"]
["index","execution_guardrail_events_kind_occurred_idx","execution_guardrail_events","CREATE INDEX execution_guardrail_events_kind_occurred_idx\n            ON execution_guardrail_events(event_kind, occurred_at)"]
["index","execution_wait_history_execution","execution_wait_history","CREATE INDEX execution_wait_history_execution\n            ON execution_wait_history(execution_id, id)"]
["index","fleet_episode_actions_by_episode","fleet_episode_actions","CREATE INDEX fleet_episode_actions_by_episode ON fleet_episode_actions(gatekeeper_event_id, created_at)"]
["index","fleet_episodes_by_reviewer","fleet_episodes","CREATE INDEX fleet_episodes_by_reviewer ON fleet_episodes(coordinator_spawn_token, review_state)\n            WHERE coordinator_spawn_token IS NOT NULL"]
["index","fleet_episodes_one_active_scope","fleet_episodes","CREATE UNIQUE INDEX fleet_episodes_one_active_scope\n            ON fleet_episodes(condition_kind, scope_json) WHERE closed_at IS NULL"]
["index","fleet_episodes_review_queue","fleet_episodes","CREATE INDEX fleet_episodes_review_queue ON fleet_episodes(review_state, opened_at)\n            WHERE closed_at IS NULL"]
["index","gatekeeper_actions_by_event","gatekeeper_actions","CREATE INDEX gatekeeper_actions_by_event\n    ON gatekeeper_actions(gatekeeper_event_id, created_at)"]
["index","gatekeeper_candidate_review_active","gatekeeper_events","CREATE INDEX gatekeeper_candidate_review_active\n             ON gatekeeper_events(state) WHERE trigger_kind = 'candidate_review'"]
["index","gatekeeper_deferred_scope_active","gatekeeper_events","CREATE INDEX gatekeeper_deferred_scope_active ON gatekeeper_events(state) WHERE trigger_kind = 'deferred_scope'"]
["index","gatekeeper_events_by_generation_state","gatekeeper_events","CREATE INDEX gatekeeper_events_by_generation_state\n        ON gatekeeper_events(coordinator_spawn_token, state) WHERE coordinator_spawn_token IS NOT NULL"]
["index","gatekeeper_events_by_product_time","gatekeeper_events","CREATE INDEX gatekeeper_events_by_product_time\n    ON gatekeeper_events(product_id, created_at DESC)"]
["index","gatekeeper_events_one_active_per_item","gatekeeper_events","CREATE UNIQUE INDEX gatekeeper_events_one_active_per_item\n    ON gatekeeper_events(work_item_id) WHERE state IN ('queued', 'evaluating')"]
["index","gatekeeper_project_plan_review_active","gatekeeper_events","CREATE INDEX gatekeeper_project_plan_review_active\n             ON gatekeeper_events(state) WHERE trigger_kind = 'project_plan_review'"]
["index","github_api_calls_caller_idx","github_api_calls","CREATE INDEX github_api_calls_caller_idx\n             ON github_api_calls(caller, started_at_ms)"]
["index","github_api_calls_started_idx","github_api_calls","CREATE INDEX github_api_calls_started_idx\n             ON github_api_calls(started_at_ms)"]
["index","github_merge_intents_active_work_item_idx","github_merge_intents","CREATE UNIQUE INDEX github_merge_intents_active_work_item_idx\n             ON github_merge_intents(work_item_id)\n             WHERE status = 'active'"]
["index","github_merge_intents_pr_head_idx","github_merge_intents","CREATE INDEX github_merge_intents_pr_head_idx\n             ON github_merge_intents(pr_url, head_sha)\n             WHERE status = 'active'"]
["index","guide_comment_outcomes_by_task","guide_comment_outcomes","CREATE INDEX guide_comment_outcomes_by_task\n             ON guide_comment_outcomes(revise_task_id)"]
["index","host_clock_samples_host_wall_idx","host_clock_samples","CREATE INDEX host_clock_samples_host_wall_idx\n            ON host_clock_samples(host_id, wall_unix_ms)"]
["index","host_clock_samples_session_wall_idx","host_clock_samples","CREATE INDEX host_clock_samples_session_wall_idx\n            ON host_clock_samples(session_id, wall_unix_ms)"]
["index","host_commands_run_idx","host_commands","CREATE INDEX host_commands_run_idx\n         ON host_commands(run_execution_id, run_generation)\n         WHERE run_execution_id IS NOT NULL"]
["index","host_commands_sequence_idx","host_commands","CREATE UNIQUE INDEX host_commands_sequence_idx\n            ON host_commands(host_id, sequence) WHERE sequence IS NOT NULL"]
["index","host_suspension_brackets_host_window_idx","host_suspension_brackets","CREATE INDEX host_suspension_brackets_host_window_idx\n            ON host_suspension_brackets(host_id, window_start_wall_unix_ms, window_end_wall_unix_ms)"]
["index","ideas_product_short_id_idx","ideas","CREATE UNIQUE INDEX ideas_product_short_id_idx\n             ON ideas(product_id, short_id) WHERE short_id IS NOT NULL"]
["index","ideas_product_status_idx","ideas","CREATE INDEX ideas_product_status_idx\n             ON ideas(product_id, status, created_at)"]
["index","idx_ci_coordinator_one_granted_per_pr","ci_coordinator_extra_attempts","CREATE UNIQUE INDEX idx_ci_coordinator_one_granted_per_pr\n            ON ci_coordinator_extra_attempts (work_item_id, pr_url)\n            WHERE granted = 1"]
["index","idx_ci_failure_classifications_job_id","ci_failure_classifications","CREATE INDEX idx_ci_failure_classifications_job_id\n            ON ci_failure_classifications (work_item_id, job_id)"]
["index","idx_ci_failure_classifications_work_item","ci_failure_classifications","CREATE INDEX idx_ci_failure_classifications_work_item\n            ON ci_failure_classifications (work_item_id, created_at DESC, id DESC)"]
["index","idx_ci_main_red_waits_active_check","ci_main_red_waits","CREATE INDEX idx_ci_main_red_waits_active_check\n             ON ci_main_red_waits(status, repo_slug, check_name)"]
["index","idx_ci_main_red_waits_parent","ci_main_red_waits","CREATE INDEX idx_ci_main_red_waits_parent\n             ON ci_main_red_waits(parent_work_item_id, status)"]
["index","idx_ci_main_red_waits_work_item","ci_main_red_waits","CREATE INDEX idx_ci_main_red_waits_work_item\n             ON ci_main_red_waits(work_item_id, status)"]
["index","idx_coord_hist_items_created","coordinator_history_items","CREATE INDEX idx_coord_hist_items_created\n            ON coordinator_history_items(created_at DESC, item_seq DESC)"]
["index","idx_coord_hist_items_session_seq","coordinator_history_items","CREATE INDEX idx_coord_hist_items_session_seq\n            ON coordinator_history_items(session_id, item_seq)"]
["index","idx_coord_hist_items_turn_seq","coordinator_history_items","CREATE INDEX idx_coord_hist_items_turn_seq\n            ON coordinator_history_items(turn_uid, item_seq)"]
["index","idx_coord_hist_turn_products_by_product","coordinator_history_turn_products","CREATE INDEX idx_coord_hist_turn_products_by_product\n            ON coordinator_history_turn_products(product_id, turn_uid)"]
["index","idx_coord_hist_turns_session","coordinator_history_turns","CREATE INDEX idx_coord_hist_turns_session\n            ON coordinator_history_turns(session_id, turn_seq)"]
["index","idx_coord_hist_turns_time","coordinator_history_turns","CREATE INDEX idx_coord_hist_turns_time\n            ON coordinator_history_turns(started_at DESC, turn_uid DESC)"]
["index","idx_coord_thread_items_by_item","coordinator_thread_items","CREATE INDEX idx_coord_thread_items_by_item\n            ON coordinator_thread_items(item_uid)"]
["index","idx_coord_thread_items_by_thread","coordinator_thread_items","CREATE INDEX idx_coord_thread_items_by_thread\n            ON coordinator_thread_items(thread_id, turn_uid, item_uid)"]
["index","idx_coord_thread_items_by_turn","coordinator_thread_items","CREATE INDEX idx_coord_thread_items_by_turn\n            ON coordinator_thread_items(turn_uid)"]
["index","idx_coord_thread_links_by_target","coordinator_thread_links","CREATE INDEX idx_coord_thread_links_by_target\n            ON coordinator_thread_links(target_kind, target_id)"]
["index","idx_coord_thread_products_by_product","coordinator_thread_products","CREATE INDEX idx_coord_thread_products_by_product\n            ON coordinator_thread_products(product_id, thread_id)"]
["index","idx_coord_threads_open_project","coordinator_threads","CREATE UNIQUE INDEX idx_coord_threads_open_project ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL AND status IN ('active','reported') AND creation_trigger != 'manual'"]
["index","idx_coord_threads_primary_project","coordinator_threads","CREATE INDEX idx_coord_threads_primary_project\n            ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL"]
["index","idx_driver_quota_snapshots_driver_id","driver_quota_snapshots","CREATE INDEX idx_driver_quota_snapshots_driver_id\n             ON driver_quota_snapshots (driver, id)"]
["index","idx_driver_quota_snapshots_observed_driver","driver_quota_snapshots","CREATE INDEX idx_driver_quota_snapshots_observed_driver\n             ON driver_quota_snapshots (observed_at_epoch_s, driver)"]
["index","idx_editorial_actions_product","editorial_actions","CREATE INDEX idx_editorial_actions_product\n             ON editorial_actions(product_id, created_at DESC)"]
["index","idx_followup_materializations_provenance_task_id","followup_materializations","CREATE INDEX idx_followup_materializations_provenance_task_id ON followup_materializations (task_id)"]
["index","idx_gatekeeper_actions_target_id","gatekeeper_actions","CREATE INDEX idx_gatekeeper_actions_target_id\n                 ON gatekeeper_actions (target_id, action_kind)"]
["index","idx_merge_confirmed_revisions_work_item","merge_confirmed_revisions","CREATE INDEX idx_merge_confirmed_revisions_work_item\n            ON merge_confirmed_revisions(work_item_id)"]
["index","idx_pr_review_batches_provenance_final_verdict_proposal_id","pr_review_batches","CREATE INDEX idx_pr_review_batches_provenance_final_verdict_proposal_id ON pr_review_batches (final_verdict_proposal_id)"]
["index","idx_pr_review_scope_decisions_cycle","pr_review_scope_decisions","CREATE INDEX idx_pr_review_scope_decisions_cycle\n    ON pr_review_scope_decisions (work_item_id, answer)"]
["index","idx_pr_review_scope_decisions_stats","pr_review_scope_decisions","CREATE INDEX idx_pr_review_scope_decisions_stats\n    ON pr_review_scope_decisions (product_id, raised_at)"]
["index","idx_pr_review_verdicts_provenance_revision_task_id","pr_review_verdicts","CREATE INDEX idx_pr_review_verdicts_provenance_revision_task_id ON pr_review_verdicts (revision_task_id)"]
["index","idx_route_decisions_decided_at","route_decisions","CREATE INDEX idx_route_decisions_decided_at\n             ON route_decisions (decided_at DESC, id DESC)"]
["index","idx_route_decisions_execution_id","route_decisions","CREATE INDEX idx_route_decisions_execution_id\n             ON route_decisions (execution_id, id)"]
["index","idx_route_decisions_snapshot_retention","route_decisions","CREATE INDEX idx_route_decisions_snapshot_retention\n             ON route_decisions (decided_at)\n             WHERE snapshot_json IS NOT NULL"]
["index","idx_task_status_audit_creation_provenance","task_status_audit","CREATE INDEX idx_task_status_audit_creation_provenance\n             ON task_status_audit (work_item_id, property, old_value, age_is_lower_bound, basis, id, actor)\n             WHERE property = 'status' AND old_value IS NULL\n               AND age_is_lower_bound = 0 AND basis != 'unknown_legacy'"]
["index","idx_tasks_board_doc_pointer","tasks","CREATE INDEX idx_tasks_board_doc_pointer ON tasks(product_id, id)\n                     WHERE doc_path IS NOT NULL"]
["index","idx_tasks_parent_kind_id","tasks","CREATE INDEX idx_tasks_parent_kind_id ON tasks(parent_task_id, kind, id)"]
["index","idx_utility_call_usage_created_at","utility_call_usage","CREATE INDEX idx_utility_call_usage_created_at\n            ON utility_call_usage(created_at)"]
["index","idx_utility_call_usage_family","utility_call_usage","CREATE INDEX idx_utility_call_usage_family\n            ON utility_call_usage(family_root_id) WHERE family_root_id IS NOT NULL"]
["index","idx_utility_call_usage_owner","utility_call_usage","CREATE INDEX idx_utility_call_usage_owner\n            ON utility_call_usage(owner_task_id) WHERE owner_task_id IS NOT NULL"]
["index","idx_work_item_file_count_allowances_work_item_id_id","work_item_file_count_allowances","CREATE INDEX idx_work_item_file_count_allowances_work_item_id_id\n             ON work_item_file_count_allowances (work_item_id, id DESC)"]
["index","magic_wand_dispatches_by_comment","magic_wand_dispatches","CREATE INDEX magic_wand_dispatches_by_comment\n             ON magic_wand_dispatches(comment_id, created_at)"]
["index","merge_intent_audit_pending","task_status_audit","CREATE INDEX merge_intent_audit_pending ON task_status_audit(id)\n            WHERE property = 'merge_intent'"]
["index","merge_intents_active_idx","merge_intents","CREATE UNIQUE INDEX merge_intents_active_idx\n            ON merge_intents(work_item_id) WHERE status = 'active'"]
["index","merge_intents_automatic_active_idx","merge_intents","CREATE INDEX merge_intents_automatic_active_idx\n            ON merge_intents(work_item_id, pr_url)\n            WHERE status = 'active' AND origin = 'automatic'"]
["index","merge_intents_by_decision","merge_intents","CREATE INDEX merge_intents_by_decision\n            ON merge_intents(decision_id)\n            WHERE decision_id IS NOT NULL"]
["index","merge_intents_by_item","merge_intents","CREATE INDEX merge_intents_by_item\n            ON merge_intents(work_item_id, created_at)"]
["index","merge_intents_on_card_idx","merge_intents","CREATE UNIQUE INDEX merge_intents_on_card_idx\n            ON merge_intents(work_item_id) WHERE on_card = 1"]
["index","merge_intents_untraced_idx","merge_intents","CREATE INDEX merge_intents_untraced_idx\n            ON merge_intents(work_item_id) WHERE traced_at IS NULL AND status != 'active'"]
["index","merge_repair_owner_questions","merge_intent_review_attempts","CREATE INDEX merge_repair_owner_questions ON merge_intent_review_attempts(intent_id, head_sha)\n            WHERE error_class = 'owner_judgement_required'"]
["index","operator_question_links_by_canonical","operator_question_links","CREATE INDEX operator_question_links_by_canonical\n            ON operator_question_links(canonical_question_id, status)"]
["index","operator_question_links_execution_idx","operator_question_links","CREATE INDEX operator_question_links_execution_idx\n        ON operator_question_links(execution_id)"]
["index","operator_question_links_one_open_per_item","operator_question_links","CREATE UNIQUE INDEX operator_question_links_one_open_per_item\n            ON operator_question_links(work_item_id) WHERE status = 'open'"]
["index","operator_questions_by_item","operator_questions","CREATE INDEX operator_questions_by_item\n            ON operator_questions(work_item_id, created_at)"]
["index","operator_questions_one_open_per_item_kind","operator_questions","CREATE UNIQUE INDEX operator_questions_one_open_per_item_kind\n             ON operator_questions(work_item_id, question_kind) WHERE status = 'open'"]
["index","origin_gaps_chain_root","origin_gaps","CREATE INDEX origin_gaps_chain_root\n             ON origin_gaps(chain_root_id, state)"]
["index","origin_gaps_origin","origin_gaps","CREATE INDEX origin_gaps_origin\n             ON origin_gaps(origin_task_id, state, created_at)"]
["index","origin_gaps_product_kind","origin_gaps","CREATE INDEX origin_gaps_product_kind\n             ON origin_gaps(product_id, blocker_kind, state)"]
["index","origin_gaps_question","origin_gaps","CREATE INDEX origin_gaps_question\n             ON origin_gaps(question_id) WHERE question_id IS NOT NULL"]
["index","planner_runs_one_per_project","planner_runs","CREATE UNIQUE INDEX planner_runs_one_per_project\n             ON planner_runs(project_id)\n             WHERE outcome IN ('running','staged','applied')"]
["index","planner_runs_project_idx","planner_runs","CREATE INDEX planner_runs_project_idx\n             ON planner_runs(project_id, created_at)"]
["index","post_start_members_island","post_start_members","CREATE INDEX post_start_members_island ON post_start_members(island, sequence)"]
["index","pr_review_batch_members_batch_idx","pr_review_batch_members","CREATE INDEX pr_review_batch_members_batch_idx\n             ON pr_review_batch_members(batch_id, role, attempt)"]
["index","pr_review_batches_cycle_root_idx","pr_review_batches","CREATE INDEX pr_review_batches_cycle_root_idx\n                 ON pr_review_batches(cycle_root_id, created_at)"]
["index","pr_review_finding_dispositions_pr_round_idx","pr_review_finding_dispositions","CREATE INDEX pr_review_finding_dispositions_pr_round_idx\n             ON pr_review_finding_dispositions(pr_url, review_round, finding_id)"]
["index","pr_review_finding_dispositions_proposal_uidx","pr_review_finding_dispositions","CREATE UNIQUE INDEX pr_review_finding_dispositions_proposal_uidx\n             ON pr_review_finding_dispositions(proposal_id)"]
["index","pr_review_finding_dispositions_question_idx","pr_review_finding_dispositions","CREATE INDEX pr_review_finding_dispositions_question_idx\n             ON pr_review_finding_dispositions(confirmation_question_id)"]
["index","pr_review_finding_dispositions_work_item_idx","pr_review_finding_dispositions","CREATE INDEX pr_review_finding_dispositions_work_item_idx\n             ON pr_review_finding_dispositions(work_item_id, created_at)"]
["index","pr_review_finding_identity_idx","pr_review_finding_dispositions","CREATE INDEX pr_review_finding_identity_idx\n         ON pr_review_finding_dispositions(pr_url, finding_id, finding_snapshot)"]
["index","pr_review_guide_attempts_comparison_idx","pr_review_guide_attempts","CREATE INDEX pr_review_guide_attempts_comparison_idx\n            ON pr_review_guide_attempts(comparison_id, created_at DESC)"]
["index","pr_review_guide_attempts_execution_idx","pr_review_guide_attempts","CREATE INDEX pr_review_guide_attempts_execution_idx\n            ON pr_review_guide_attempts(execution_id) WHERE execution_id IS NOT NULL"]
["index","pr_review_guide_attempts_idempotency_idx","pr_review_guide_attempts","CREATE UNIQUE INDEX pr_review_guide_attempts_idempotency_idx\n            ON pr_review_guide_attempts(series_id, idempotency_token)\n            WHERE idempotency_token IS NOT NULL"]
["index","pr_review_guide_attempts_one_live_series","pr_review_guide_attempts","CREATE UNIQUE INDEX pr_review_guide_attempts_one_live_series\n           ON pr_review_guide_attempts(series_id) WHERE status IN ('queued', 'running')"]
["index","pr_review_guide_attempts_series_idx","pr_review_guide_attempts","CREATE INDEX pr_review_guide_attempts_series_idx\n            ON pr_review_guide_attempts(series_id, request_epoch DESC)"]
["index","pr_review_guide_source_comparisons_series_sequence_idx","pr_review_guide_source_comparisons","CREATE INDEX pr_review_guide_source_comparisons_series_sequence_idx\n            ON pr_review_guide_source_comparisons(series_id, observation_sequence DESC, captured_at DESC)"]
["index","pr_review_guide_source_series_observation_idx","pr_review_guide_source_series","CREATE INDEX pr_review_guide_source_series_observation_idx\n            ON pr_review_guide_source_series(root_task_id, latest_observation_sequence DESC, id DESC)"]
["index","pr_review_guide_updates_previous_version_idx","pr_review_guide_updates","CREATE INDEX pr_review_guide_updates_previous_version_idx\n             ON pr_review_guide_updates(previous_version_id)"]
["index","pr_review_guide_versions_attempt_idx","pr_review_guide_versions","CREATE INDEX pr_review_guide_versions_attempt_idx\n             ON pr_review_guide_versions(attempt_id)"]
["index","pr_review_guide_versions_comparison_idx","pr_review_guide_versions","CREATE INDEX pr_review_guide_versions_comparison_idx\n             ON pr_review_guide_versions(comparison_id)"]
["index","pr_review_guide_versions_series_idx","pr_review_guide_versions","CREATE INDEX pr_review_guide_versions_series_idx\n            ON pr_review_guide_versions(series_id, generated_at DESC)"]
["index","pr_review_verdicts_batch_id_uidx","pr_review_verdicts","CREATE UNIQUE INDEX pr_review_verdicts_batch_id_uidx\n             ON pr_review_verdicts(batch_id) WHERE batch_id IS NOT NULL"]
["index","pr_review_verdicts_execution_idx","pr_review_verdicts","CREATE INDEX pr_review_verdicts_execution_idx\n             ON pr_review_verdicts(execution_id)"]
["index","pr_review_verdicts_proposal_id_uidx","pr_review_verdicts","CREATE UNIQUE INDEX pr_review_verdicts_proposal_id_uidx\n             ON pr_review_verdicts(proposal_id) WHERE proposal_id IS NOT NULL"]
["index","pr_review_verdicts_revision_idx","pr_review_verdicts","CREATE INDEX pr_review_verdicts_revision_idx\n         ON pr_review_verdicts(work_item_id, revision_task_id)\n         WHERE revision_task_id IS NOT NULL AND revision_task_id != ''"]
["index","pr_review_verdicts_work_item_idx","pr_review_verdicts","CREATE INDEX pr_review_verdicts_work_item_idx\n             ON pr_review_verdicts(work_item_id, created_at)"]
["index","product_decisions_product_short_id_idx","product_decisions","CREATE UNIQUE INDEX product_decisions_product_short_id_idx\n             ON product_decisions(product_id, short_id) WHERE short_id IS NOT NULL"]
["index","product_decisions_product_status_idx","product_decisions","CREATE INDEX product_decisions_product_status_idx\n             ON product_decisions(product_id, status, created_at)"]
["index","progression_actions_by_item","progression_actions","CREATE INDEX progression_actions_by_item\n            ON progression_actions(work_item_id, verb, stuck_kind)"]
["index","progression_actions_one_per_fingerprint","progression_actions","CREATE UNIQUE INDEX progression_actions_one_per_fingerprint\n            ON progression_actions(work_item_id, fingerprint, verb)"]
["index","progression_network_items_active","progression_network_items","CREATE INDEX progression_network_items_active\n            ON progression_network_items(active, verdict, host_id, endpoint)"]
["index","project_plan_proposals_pr_head_idx","project_plan_proposals","CREATE INDEX project_plan_proposals_pr_head_idx\n             ON project_plan_proposals(pr_url, pr_head_sha)"]
["index","project_property_audit_project_idx","project_property_audit","CREATE INDEX project_property_audit_project_idx\n                ON project_property_audit(project_id, changed_at)"]
["index","projects_product_short_id_idx","projects","CREATE UNIQUE INDEX projects_product_short_id_idx\n        ON projects(product_id, short_id) WHERE short_id IS NOT NULL"]
["index","projects_product_slug_idx","projects","CREATE UNIQUE INDEX projects_product_slug_idx\n        ON projects(product_id, slug)"]
["index","review_driver_batch_head","pr_review_batches","CREATE INDEX review_driver_batch_head\n           ON pr_review_batches(cycle_root_id, phase, target_sha, generation DESC)"]
["index","review_driver_events_batch","review_driver_events","CREATE INDEX review_driver_events_batch ON review_driver_events(batch_id, id)"]
["index","review_driver_events_member","review_driver_events","CREATE INDEX review_driver_events_member ON review_driver_events(member_id, id)"]
["index","spoke_assignments_lease_idx","spoke_assignments","CREATE INDEX spoke_assignments_lease_idx\n            ON spoke_assignments(host_id, lease_id) WHERE lease_id IS NOT NULL"]
["index","spoke_assignments_open_idx","spoke_assignments","CREATE UNIQUE INDEX spoke_assignments_open_idx\n            ON spoke_assignments(execution_id) WHERE resolved_at_ms IS NULL"]
["index","spoke_custody_kind_idx","spoke_custody","CREATE INDEX spoke_custody_kind_idx\n            ON spoke_custody(execution_id, kind, source_sequence)"]
["index","spoke_effects_key_idx","spoke_effects","CREATE UNIQUE INDEX spoke_effects_key_idx\n            ON spoke_effects(host_id, effect_kind, effect_key)"]
["index","spoke_effects_pending_idx","spoke_effects","CREATE INDEX spoke_effects_pending_idx\n            ON spoke_effects(host_id, sequence) WHERE state = 'pending'"]
["index","sqlite_autoindex_answer_agent_runs_1","answer_agent_runs",null]
["index","sqlite_autoindex_attention_group_short_id_sequences_1","attention_group_short_id_sequences",null]
["index","sqlite_autoindex_attention_groups_1","attention_groups",null]
["index","sqlite_autoindex_attention_merges_1","attention_merges",null]
["index","sqlite_autoindex_attentions_1","attentions",null]
["index","sqlite_autoindex_auto_merge_controls_1","auto_merge_controls",null]
["index","sqlite_autoindex_auto_merge_current_1","auto_merge_current",null]
["index","sqlite_autoindex_auto_merge_decisions_1","auto_merge_decisions",null]
["index","sqlite_autoindex_automation_dedup_suppressions_1","automation_dedup_suppressions",null]
["index","sqlite_autoindex_automation_runs_1","automation_runs",null]
["index","sqlite_autoindex_automation_short_id_sequences_1","automation_short_id_sequences",null]
["index","sqlite_autoindex_automations_1","automations",null]
["index","sqlite_autoindex_boothby_actions_1","boothby_actions",null]
["index","sqlite_autoindex_boothby_cursors_1","boothby_cursors",null]
["index","sqlite_autoindex_boothby_findings_1","boothby_findings",null]
["index","sqlite_autoindex_boothby_findings_2","boothby_findings",null]
["index","sqlite_autoindex_boothby_passes_1","boothby_passes",null]
["index","sqlite_autoindex_candidate_origins_1","candidate_origins",null]
["index","sqlite_autoindex_candidate_origins_2","candidate_origins",null]
["index","sqlite_autoindex_candidate_reviews_1","candidate_reviews",null]
["index","sqlite_autoindex_candidate_reviews_2","candidate_reviews",null]
["index","sqlite_autoindex_candidate_tasks_1","candidate_tasks",null]
["index","sqlite_autoindex_ci_coordinator_extra_attempts_1","ci_coordinator_extra_attempts",null]
["index","sqlite_autoindex_ci_coordinator_extra_attempts_2","ci_coordinator_extra_attempts",null]
["index","sqlite_autoindex_ci_failure_classifications_1","ci_failure_classifications",null]
["index","sqlite_autoindex_ci_failure_classifications_2","ci_failure_classifications",null]
["index","sqlite_autoindex_ci_failure_suppressions_1","ci_failure_suppressions",null]
["index","sqlite_autoindex_ci_head_first_observations_1","ci_head_first_observations",null]
["index","sqlite_autoindex_ci_inflight_observations_1","ci_inflight_observations",null]
["index","sqlite_autoindex_ci_main_red_waits_1","ci_main_red_waits",null]
["index","sqlite_autoindex_ci_merge_rebases_1","ci_merge_rebases",null]
["index","sqlite_autoindex_ci_remediations_1","ci_remediations",null]
["index","sqlite_autoindex_ci_remediations_2","ci_remediations",null]
["index","sqlite_autoindex_ci_repair_outcomes_1","ci_repair_outcomes",null]
["index","sqlite_autoindex_comment_thread_entries_1","comment_thread_entries",null]
["index","sqlite_autoindex_conflict_resolutions_1","conflict_resolutions",null]
["index","sqlite_autoindex_conflict_resolutions_2","conflict_resolutions",null]
["index","sqlite_autoindex_coordinator_history_items_1","coordinator_history_items",null]
["index","sqlite_autoindex_coordinator_history_sessions_1","coordinator_history_sessions",null]
["index","sqlite_autoindex_coordinator_history_sessions_2","coordinator_history_sessions",null]
["index","sqlite_autoindex_coordinator_history_sessions_3","coordinator_history_sessions",null]
["index","sqlite_autoindex_coordinator_history_turn_products_1","coordinator_history_turn_products",null]
["index","sqlite_autoindex_coordinator_history_turns_1","coordinator_history_turns",null]
["index","sqlite_autoindex_coordinator_thread_agent_activity_1","coordinator_thread_agent_activity",null]
["index","sqlite_autoindex_coordinator_thread_items_1","coordinator_thread_items",null]
["index","sqlite_autoindex_coordinator_thread_links_1","coordinator_thread_links",null]
["index","sqlite_autoindex_coordinator_thread_notices_1","coordinator_thread_notices",null]
["index","sqlite_autoindex_coordinator_thread_products_1","coordinator_thread_products",null]
["index","sqlite_autoindex_coordinator_thread_rpc_observations_1","coordinator_thread_rpc_observations",null]
["index","sqlite_autoindex_coordinator_thread_work_states_1","coordinator_thread_work_states",null]
["index","sqlite_autoindex_coordinator_threads_1","coordinator_threads",null]
["index","sqlite_autoindex_coordinator_usage_capture_state_1","coordinator_usage_capture_state",null]
["index","sqlite_autoindex_coordinator_usage_facts_1","coordinator_usage_facts",null]
["index","sqlite_autoindex_coordinator_usage_slices_1","coordinator_usage_slices",null]
["index","sqlite_autoindex_coordinator_usage_slices_2","coordinator_usage_slices",null]
["index","sqlite_autoindex_critical_request_changes_1","critical_request_changes",null]
["index","sqlite_autoindex_critical_requests_1","critical_requests",null]
["index","sqlite_autoindex_decision_short_id_sequences_1","decision_short_id_sequences",null]
["index","sqlite_autoindex_deferred_scope_owner_decisions_1","deferred_scope_owner_decisions",null]
["index","sqlite_autoindex_deferred_scope_reviews_1","deferred_scope_reviews",null]
["index","sqlite_autoindex_deferred_scope_reviews_2","deferred_scope_reviews",null]
["index","sqlite_autoindex_dependency_cycle_members_1","dependency_cycle_members",null]
["index","sqlite_autoindex_dispatch_start_failures_1","dispatch_start_failures",null]
["index","sqlite_autoindex_effort_escalations_1","effort_escalations",null]
["index","sqlite_autoindex_engine_availability_intervals_1","engine_availability_intervals",null]
["index","sqlite_autoindex_engine_host_sessions_1","engine_host_sessions",null]
["index","sqlite_autoindex_execution_bookmarks_1","execution_bookmarks",null]
["index","sqlite_autoindex_execution_declared_waits_1","execution_declared_waits",null]
["index","sqlite_autoindex_execution_declared_waits_2","execution_declared_waits",null]
["index","sqlite_autoindex_execution_driver_decisions_1","execution_driver_decisions",null]
["index","sqlite_autoindex_execution_excluded_workspaces_1","execution_excluded_workspaces",null]
["index","sqlite_autoindex_execution_guardrail_events_1","execution_guardrail_events",null]
["index","sqlite_autoindex_execution_guardrail_events_2","execution_guardrail_events",null]
["index","sqlite_autoindex_execution_restore_reports_1","execution_restore_reports",null]
["index","sqlite_autoindex_execution_sol_decisions_1","execution_sol_decisions",null]
["index","sqlite_autoindex_execution_state_transitions_1","execution_state_transitions",null]
["index","sqlite_autoindex_execution_wait_resumes_1","execution_wait_resumes",null]
["index","sqlite_autoindex_finding_decision_explanations_1","finding_decision_explanations",null]
["index","sqlite_autoindex_fleet_episode_actions_1","fleet_episode_actions",null]
["index","sqlite_autoindex_fleet_episodes_1","fleet_episodes",null]
["index","sqlite_autoindex_followup_materializations_1","followup_materializations",null]
["index","sqlite_autoindex_followup_materializations_2","followup_materializations",null]
["index","sqlite_autoindex_gatekeeper_actions_1","gatekeeper_actions",null]
["index","sqlite_autoindex_gatekeeper_event_operator_edits_1","gatekeeper_event_operator_edits",null]
["index","sqlite_autoindex_gatekeeper_events_1","gatekeeper_events",null]
["index","sqlite_autoindex_github_merge_intents_1","github_merge_intents",null]
["index","sqlite_autoindex_guide_comment_outcomes_1","guide_comment_outcomes",null]
["index","sqlite_autoindex_host_capabilities_1","host_capabilities",null]
["index","sqlite_autoindex_host_clock_samples_1","host_clock_samples",null]
["index","sqlite_autoindex_host_command_journals_1","host_command_journals",null]
["index","sqlite_autoindex_host_commands_1","host_commands",null]
["index","sqlite_autoindex_host_suspension_brackets_1","host_suspension_brackets",null]
["index","sqlite_autoindex_host_transports_1","host_transports",null]
["index","sqlite_autoindex_hosts_1","hosts",null]
["index","sqlite_autoindex_idea_short_id_sequences_1","idea_short_id_sequences",null]
["index","sqlite_autoindex_ideas_1","ideas",null]
["index","sqlite_autoindex_legacy_destinations_1","legacy_destinations",null]
["index","sqlite_autoindex_legacy_store_cleanups_1","legacy_store_cleanups",null]
["index","sqlite_autoindex_magic_wand_dispatches_1","magic_wand_dispatches",null]
["index","sqlite_autoindex_merge_confirmed_revisions_1","merge_confirmed_revisions",null]
["index","sqlite_autoindex_merge_conflict_owed_fixes_1","merge_conflict_owed_fixes",null]
["index","sqlite_autoindex_merge_github_retries_1","merge_github_retries",null]
["index","sqlite_autoindex_merge_intent_review_attempts_1","merge_intent_review_attempts",null]
["index","sqlite_autoindex_merge_intents_1","merge_intents",null]
["index","sqlite_autoindex_merge_request_endings_1","merge_request_endings",null]
["index","sqlite_autoindex_metadata_1","metadata",null]
["index","sqlite_autoindex_metrics_counter_1","metrics_counter",null]
["index","sqlite_autoindex_metrics_gauge_1","metrics_gauge",null]
["index","sqlite_autoindex_network_probe_results_1","network_probe_results",null]
["index","sqlite_autoindex_operator_question_links_1","operator_question_links",null]
["index","sqlite_autoindex_operator_questions_1","operator_questions",null]
["index","sqlite_autoindex_origin_gaps_1","origin_gaps",null]
["index","sqlite_autoindex_origin_gaps_2","origin_gaps",null]
["index","sqlite_autoindex_pane_summaries_1","pane_summaries",null]
["index","sqlite_autoindex_parking_cancelled_executions_1","parking_cancelled_executions",null]
["index","sqlite_autoindex_planner_runs_1","planner_runs",null]
["index","sqlite_autoindex_post_start_items_1","post_start_items",null]
["index","sqlite_autoindex_post_start_members_1","post_start_members",null]
["index","sqlite_autoindex_post_start_members_2","post_start_members",null]
["index","sqlite_autoindex_post_start_pairs_1","post_start_pairs",null]
["index","sqlite_autoindex_post_start_resets_1","post_start_resets",null]
["index","sqlite_autoindex_post_start_terminals_1","post_start_terminals",null]
["index","sqlite_autoindex_pr_family_outcomes_1","pr_family_outcomes",null]
["index","sqlite_autoindex_pr_merge_evidence_1","pr_merge_evidence",null]
["index","sqlite_autoindex_pr_review_batch_members_1","pr_review_batch_members",null]
["index","sqlite_autoindex_pr_review_batch_members_2","pr_review_batch_members",null]
["index","sqlite_autoindex_pr_review_batch_members_3","pr_review_batch_members",null]
["index","sqlite_autoindex_pr_review_batches_1","pr_review_batches",null]
["index","sqlite_autoindex_pr_review_batches_2","pr_review_batches",null]
["index","sqlite_autoindex_pr_review_finding_dispositions_1","pr_review_finding_dispositions",null]
["index","sqlite_autoindex_pr_review_guide_attempts_1","pr_review_guide_attempts",null]
["index","sqlite_autoindex_pr_review_guide_automatic_attempts_1","pr_review_guide_automatic_attempts",null]
["index","sqlite_autoindex_pr_review_guide_head_ancestry_1","pr_review_guide_head_ancestry",null]
["index","sqlite_autoindex_pr_review_guide_request_tokens_1","pr_review_guide_request_tokens",null]
["index","sqlite_autoindex_pr_review_guide_revision_heads_1","pr_review_guide_revision_heads",null]
["index","sqlite_autoindex_pr_review_guide_source_comparisons_1","pr_review_guide_source_comparisons",null]
["index","sqlite_autoindex_pr_review_guide_source_comparisons_2","pr_review_guide_source_comparisons",null]
["index","sqlite_autoindex_pr_review_guide_source_series_1","pr_review_guide_source_series",null]
["index","sqlite_autoindex_pr_review_guide_source_series_2","pr_review_guide_source_series",null]
["index","sqlite_autoindex_pr_review_guide_terminal_observations_1","pr_review_guide_terminal_observations",null]
["index","sqlite_autoindex_pr_review_guide_updates_1","pr_review_guide_updates",null]
["index","sqlite_autoindex_pr_review_guide_versions_1","pr_review_guide_versions",null]
["index","sqlite_autoindex_pr_review_scope_decisions_1","pr_review_scope_decisions",null]
["index","sqlite_autoindex_pr_review_scope_decisions_2","pr_review_scope_decisions",null]
["index","sqlite_autoindex_pr_review_verdicts_1","pr_review_verdicts",null]
["index","sqlite_autoindex_product_decisions_1","product_decisions",null]
["index","sqlite_autoindex_products_1","products",null]
["index","sqlite_autoindex_products_2","products",null]
["index","sqlite_autoindex_progression_actions_1","progression_actions",null]
["index","sqlite_autoindex_progression_ladder_1","progression_ladder",null]
["index","sqlite_autoindex_progression_network_items_1","progression_network_items",null]
["index","sqlite_autoindex_progression_question_prior_state_1","progression_question_prior_state",null]
["index","sqlite_autoindex_project_plan_proposals_1","project_plan_proposals",null]
["index","sqlite_autoindex_project_postmortem_signals_1","project_postmortem_signals",null]
["index","sqlite_autoindex_project_property_audit_1","project_property_audit",null]
["index","sqlite_autoindex_projects_1","projects",null]
["index","sqlite_autoindex_question_promotion_notifications_1","question_promotion_notifications",null]
["index","sqlite_autoindex_short_id_sequences_1","short_id_sequences",null]
["index","sqlite_autoindex_sol_failed_work_items_1","sol_failed_work_items",null]
["index","sqlite_autoindex_sol_pr_outcomes_1","sol_pr_outcomes",null]
["index","sqlite_autoindex_spoke_applied_writes_1","spoke_applied_writes",null]
["index","sqlite_autoindex_spoke_assignments_1","spoke_assignments",null]
["index","sqlite_autoindex_spoke_assignments_2","spoke_assignments",null]
["index","sqlite_autoindex_spoke_assignments_3","spoke_assignments",null]
["index","sqlite_autoindex_spoke_custody_1","spoke_custody",null]
["index","sqlite_autoindex_spoke_effects_1","spoke_effects",null]
["index","sqlite_autoindex_spoke_ingress_1","spoke_ingress",null]
["index","sqlite_autoindex_spoke_journals_1","spoke_journals",null]
["index","sqlite_autoindex_spoke_pane_observations_1","spoke_pane_observations",null]
["index","sqlite_autoindex_spoke_projection_1","spoke_projection",null]
["index","sqlite_autoindex_spoke_turn_state_1","spoke_turn_state",null]
["index","sqlite_autoindex_task_auto_stop_ack_1","task_auto_stop_ack",null]
["index","sqlite_autoindex_task_blocked_signals_1","task_blocked_signals",null]
["index","sqlite_autoindex_task_targets_1","task_targets",null]
["index","sqlite_autoindex_tasks_1","tasks",null]
["index","sqlite_autoindex_trunk_merge_intents_1","trunk_merge_intents",null]
["index","sqlite_autoindex_utility_call_usage_1","utility_call_usage",null]
["index","sqlite_autoindex_work_attachments_1","work_attachments",null]
["index","sqlite_autoindex_work_attachments_2","work_attachments",null]
["index","sqlite_autoindex_work_attention_items_1","work_attention_items",null]
["index","sqlite_autoindex_work_capability_requirements_1","work_capability_requirements",null]
["index","sqlite_autoindex_work_comments_1","work_comments",null]
["index","sqlite_autoindex_work_executions_1","work_executions",null]
["index","sqlite_autoindex_work_item_creation_provenance_1","work_item_creation_provenance",null]
["index","sqlite_autoindex_work_item_creation_triggers_1","work_item_creation_triggers",null]
["index","sqlite_autoindex_work_item_dependencies_1","work_item_dependencies",null]
["index","sqlite_autoindex_work_item_target_repo_1","work_item_target_repo",null]
["index","sqlite_autoindex_work_runs_1","work_runs",null]
["index","sqlite_autoindex_worker_proposals_1","worker_proposals",null]
["index","sqlite_autoindex_worker_proposals_2","worker_proposals",null]
["index","task_blocked_signals_active_idx","task_blocked_signals","CREATE INDEX task_blocked_signals_active_idx\n             ON task_blocked_signals(work_item_id, reason)\n             WHERE cleared_at IS NULL"]
["index","task_status_audit_item_event","task_status_audit","CREATE INDEX task_status_audit_item_event\n            ON task_status_audit(work_item_id, id)"]
["index","task_status_audit_item_property","task_status_audit","CREATE INDEX task_status_audit_item_property\n            ON task_status_audit(work_item_id, property, id)"]
["index","task_status_audit_operation_id","task_status_audit","CREATE INDEX task_status_audit_operation_id\n            ON task_status_audit(operation_id) WHERE operation_id IS NOT NULL"]
["index","task_targets_kind_value_idx","task_targets","CREATE INDEX task_targets_kind_value_idx\n             ON task_targets(kind, value)"]
["index","task_targets_task_id_idx","task_targets","CREATE INDEX task_targets_task_id_idx\n             ON task_targets(task_id)"]
["index","tasks_dispatch_failed_idx","tasks","CREATE INDEX tasks_dispatch_failed_idx\n        ON tasks(id)\n        WHERE dispatch_failed_reason IS NOT NULL"]
["index","tasks_external_ref_bound_uniq","tasks","CREATE UNIQUE INDEX tasks_external_ref_bound_uniq\n        ON tasks (external_ref_kind, external_ref_canonical_id)\n        WHERE external_ref_canonical_id IS NOT NULL\n          AND external_ref_unbound_at  IS NULL\n          AND deleted_at               IS NULL"]
["index","tasks_external_ref_idx","tasks","CREATE INDEX tasks_external_ref_idx\n        ON tasks (external_ref_kind, external_ref_canonical_id)\n        WHERE external_ref_canonical_id IS NOT NULL"]
["index","tasks_merge_queue_live_idx","tasks","CREATE INDEX tasks_merge_queue_live_idx\n        ON tasks(id)\n        WHERE merge_queue_state IS NOT NULL\n          AND status NOT IN ('done', 'archived')\n          AND deleted_at IS NULL"]
["index","tasks_open_idx","tasks","CREATE INDEX tasks_open_idx\n        ON tasks(status, deleted_at)\n        WHERE status NOT IN ('done', 'archived')"]
["index","tasks_open_pr_idx","tasks","CREATE INDEX tasks_open_pr_idx\n        ON tasks(id)\n        WHERE status NOT IN ('done', 'archived')\n          AND deleted_at IS NULL\n          AND pr_url IS NOT NULL AND pr_url != ''"]
["index","tasks_origin_pr_url_idx","tasks","CREATE INDEX tasks_origin_pr_url_idx\n        ON tasks(id)\n        WHERE deleted_at IS NULL AND origin_pr_number IS NOT NULL\n          AND pr_url IS NOT NULL AND pr_url != ''"]
["index","tasks_positioning_refused_idx","tasks","CREATE INDEX tasks_positioning_refused_idx\n        ON tasks(id)\n        WHERE deleted_at IS NULL AND blocked_reason = 'workspace_positioning_refused'"]
["index","tasks_pr_url_idx","tasks","CREATE INDEX tasks_pr_url_idx ON tasks(pr_url) WHERE pr_url IS NOT NULL"]
["index","tasks_pr_url_live_non_revision_idx","tasks","CREATE INDEX tasks_pr_url_live_non_revision_idx\n        ON tasks(pr_url)\n        WHERE pr_url IS NOT NULL AND pr_url != ''\n          AND deleted_at IS NULL AND kind != 'revision'"]
["index","tasks_product_idx","tasks","CREATE INDEX tasks_product_idx\n        ON tasks(product_id, kind, deleted_at)"]
["index","tasks_product_short_id_idx","tasks","CREATE UNIQUE INDEX tasks_product_short_id_idx\n        ON tasks(product_id, short_id) WHERE short_id IS NOT NULL"]
["index","tasks_progression_created_via_idx","tasks","CREATE INDEX tasks_progression_created_via_idx\n        ON tasks(created_via)\n        WHERE created_via LIKE 'progression:%'"]
["index","tasks_project_idx","tasks","CREATE INDEX tasks_project_idx\n        ON tasks(project_id, deleted_at, ordinal)"]
["index","tasks_repo_idx","tasks","CREATE INDEX tasks_repo_idx\n        ON tasks(repo_remote_url, deleted_at) WHERE repo_remote_url IS NOT NULL"]
["index","tasks_source_automation_idx","tasks","CREATE INDEX tasks_source_automation_idx\n             ON tasks(source_automation_id, status) WHERE source_automation_id IS NOT NULL"]
["index","tasks_status_idx","tasks","CREATE INDEX tasks_status_idx\n        ON tasks(status, deleted_at)"]
["index","trunk_merge_intents_active_work_item_idx","trunk_merge_intents","CREATE UNIQUE INDEX trunk_merge_intents_active_work_item_idx\n             ON trunk_merge_intents(work_item_id)\n             WHERE status = 'active'"]
["index","trunk_merge_intents_adopted_episode_idx","trunk_merge_intents","CREATE INDEX trunk_merge_intents_adopted_episode_idx\n             ON trunk_merge_intents(work_item_id, adopted_at_head_sha, adopted_at_check_completed_at)"]
["index","trunk_merge_intents_status_idx","trunk_merge_intents","CREATE INDEX trunk_merge_intents_status_idx\n             ON trunk_merge_intents(status)"]
["index","trunk_merge_intents_work_item_idx","trunk_merge_intents","CREATE INDEX trunk_merge_intents_work_item_idx\n             ON trunk_merge_intents(work_item_id)"]
["index","work_attachments_digest_idx","work_attachments","CREATE INDEX work_attachments_digest_idx\n             ON work_attachments(content_digest)"]
["index","work_attachments_work_item_idx","work_attachments","CREATE INDEX work_attachments_work_item_idx\n             ON work_attachments(work_item_id, created_at)"]
["index","work_attention_items_execution_idx","work_attention_items","CREATE INDEX work_attention_items_execution_idx\n                ON work_attention_items(execution_id, created_at)"]
["index","work_attention_items_open_kind_idx","work_attention_items","CREATE INDEX work_attention_items_open_kind_idx ON work_attention_items(kind) WHERE status = 'open'"]
["index","work_attention_items_work_item_idx","work_attention_items","CREATE INDEX work_attention_items_work_item_idx\n            ON work_attention_items(work_item_id, created_at)"]
["index","work_comments_by_artifact","work_comments","CREATE INDEX work_comments_by_artifact\n             ON work_comments(artifact_kind, artifact_id, status)"]
["index","work_comments_by_revise_task","work_comments","CREATE INDEX work_comments_by_revise_task ON work_comments(revise_task_id)"]
["index","work_comments_guide_version_idx","work_comments","CREATE INDEX work_comments_guide_version_idx ON work_comments(guide_version_id)"]
["index","work_executions_duration_window_idx","work_executions","CREATE INDEX work_executions_duration_window_idx ON work_executions(CAST(COALESCE(started_at, created_at) AS INTEGER))"]
["index","work_executions_experiment_arms_window_idx","work_executions","CREATE INDEX work_executions_experiment_arms_window_idx\n        ON work_executions(CAST(COALESCE(started_at, created_at) AS INTEGER), kind, experiment_arms)\n        WHERE experiment_arms IS NOT NULL"]
["index","work_executions_finished_at_idx","work_executions","CREATE INDEX work_executions_finished_at_idx\n        ON work_executions(CAST(finished_at AS INTEGER))"]
["index","work_executions_in_flight_idx","work_executions","CREATE INDEX work_executions_in_flight_idx\n     ON work_executions(created_at, id, repo_remote_url, workspace_path)\n     WHERE status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')\n       AND cube_lease_id IS NOT NULL"]
["index","work_executions_item_kind_status_finished_idx","work_executions","CREATE INDEX work_executions_item_kind_status_finished_idx\n     ON work_executions(work_item_id, kind, status, finished_at)"]
["index","work_executions_live_work_item_idx","work_executions","CREATE INDEX work_executions_live_work_item_idx\n        ON work_executions(work_item_id, created_at, id)\n        WHERE kind != 'progression' AND status IN ('running', 'waiting_human')"]
["index","work_executions_never_started_prunable_idx","work_executions","CREATE INDEX work_executions_never_started_prunable_idx\n        ON work_executions(work_item_id, created_at, id)\n        WHERE started_at IS NULL\n          AND status IN ('abandoned', 'failed', 'orphaned', 'cancelled')"]
["index","work_executions_null_arms_owner_task_idx","work_executions","CREATE INDEX work_executions_null_arms_owner_task_idx\n        ON work_executions(owner_task_id, CAST(COALESCE(started_at, created_at) AS INTEGER))\n        WHERE experiment_arms IS NULL AND owner_task_id IS NOT NULL"]
["index","work_executions_null_arms_work_item_idx","work_executions","CREATE INDEX work_executions_null_arms_work_item_idx\n        ON work_executions(work_item_id, CAST(COALESCE(started_at, created_at) AS INTEGER))\n        WHERE experiment_arms IS NULL"]
["index","work_executions_operator_forced_idx","work_executions","CREATE INDEX work_executions_operator_forced_idx\n           ON work_executions(work_item_id) WHERE operator_forced_admission = 1"]
["index","work_executions_owner_task_idx","work_executions","CREATE INDEX work_executions_owner_task_idx\n             ON work_executions(owner_task_id) WHERE owner_task_id IS NOT NULL"]
["index","work_executions_preserved_commit_idx","work_executions","CREATE INDEX work_executions_preserved_commit_idx\n        ON work_executions(id)\n        WHERE preserved_commit_id IS NOT NULL"]
["index","work_executions_ready_idx","work_executions","CREATE INDEX work_executions_ready_idx\n                ON work_executions(status, priority, created_at)"]
["index","work_executions_terminal_lease_idx","work_executions","CREATE INDEX work_executions_terminal_lease_idx\n        ON work_executions(created_at, id)\n        WHERE cube_lease_id IS NOT NULL\n          AND status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')"]
["index","work_executions_work_item_idx","work_executions","CREATE INDEX work_executions_work_item_idx\n                ON work_executions(work_item_id, created_at)"]
["index","work_item_dependencies_dependent_idx","work_item_dependencies","CREATE INDEX work_item_dependencies_dependent_idx\n                ON work_item_dependencies(dependent_id, relation)"]
["index","work_item_dependencies_prereq_idx","work_item_dependencies","CREATE INDEX work_item_dependencies_prereq_idx\n                ON work_item_dependencies(prerequisite_id, relation)"]
["index","work_runs_created_at_idx","work_runs","CREATE INDEX work_runs_created_at_idx\n             ON work_runs(CAST(created_at AS INTEGER), id)"]
["index","work_runs_duration_covering_idx","work_runs","CREATE INDEX work_runs_duration_covering_idx\n        ON work_runs(execution_id, id, agent_active_ms, host_id, experiment_matches)"]
["index","work_runs_ephemeral_transcript_idx","work_runs","CREATE INDEX work_runs_ephemeral_transcript_idx\n        ON work_runs(id)\n        WHERE transcript_path IS NOT NULL\n          AND (instr(transcript_path, '/boss-grok-homes/') > 0\n            OR instr(transcript_path, '/boss-codex-homes/') > 0)"]
["index","work_runs_execution_idx","work_runs","CREATE INDEX work_runs_execution_idx\n                ON work_runs(execution_id, created_at)"]
["index","work_runs_execution_latest_idx","work_runs","CREATE INDEX work_runs_execution_latest_idx\n        ON work_runs(execution_id, created_at, id, status)"]
["index","work_runs_execution_persona_lease","work_runs","CREATE UNIQUE INDEX work_runs_execution_persona_lease ON work_runs(execution_id)\n             WHERE persona_lease_active = 1"]
["index","work_runs_finished_at_epoch_idx","work_runs","CREATE INDEX work_runs_finished_at_epoch_idx\n             ON work_runs(CAST(finished_at AS INTEGER))\n             WHERE finished_at IS NOT NULL"]
["index","work_runs_live_persona","work_runs","CREATE UNIQUE INDEX work_runs_live_persona ON work_runs(persona)\n             WHERE persona_lease_active = 1"]
["index","work_runs_local_shell_ended_idx","work_runs","CREATE INDEX work_runs_local_shell_ended_idx\n        ON work_runs(CAST(COALESCE(finished_at, created_at) AS INTEGER))\n        WHERE host_id = 'local' AND shell_pid > 0"]
["index","work_runs_tmux_spawn_token_idx","work_runs","CREATE UNIQUE INDEX work_runs_tmux_spawn_token_idx\n                ON work_runs(tmux_spawn_token)\n                WHERE tmux_spawn_token IS NOT NULL"]
["index","work_runs_unfinished_idx","work_runs","CREATE INDEX work_runs_unfinished_idx\n             ON work_runs(execution_id, id)\n             WHERE finished_at IS NULL"]
["index","work_runs_usage_updated_at_idx","work_runs","CREATE INDEX work_runs_usage_updated_at_idx\n             ON work_runs(usage_updated_at)\n             WHERE usage_updated_at IS NOT NULL"]
["index","worker_launch_evidence_execution","worker_launch_evidence","CREATE INDEX worker_launch_evidence_execution ON worker_launch_evidence(execution_id, id)"]
["index","worker_proposals_undecided_idx","worker_proposals","CREATE INDEX worker_proposals_undecided_idx\n        ON worker_proposals(kind, created_at, id)\n        WHERE state = 'proposed'"]
["index","worker_proposals_work_item_idx","worker_proposals","CREATE INDEX worker_proposals_work_item_idx\n             ON worker_proposals(work_item_id, created_at)"]
["table","answer_agent_runs","answer_agent_runs","CREATE TABLE answer_agent_runs (\n             id                 TEXT PRIMARY KEY,\n             comment_id         TEXT NOT NULL REFERENCES work_comments(id),\n             artifact_kind      TEXT NOT NULL,\n             artifact_id        TEXT NOT NULL,\n             doc_version        TEXT NOT NULL,\n             thread_turn        INTEGER NOT NULL DEFAULT 0,\n             status             TEXT NOT NULL,\n             workspace_lease_id TEXT,\n             reply_body         TEXT,\n             error_kind         TEXT,\n             created_at         TEXT NOT NULL,\n             completed_at       TEXT,\n             execution_id       TEXT REFERENCES work_executions(id) ON DELETE SET NULL\n         , workspace_positioned INTEGER)"]
["table","attention_group_short_id_sequences","attention_group_short_id_sequences","CREATE TABLE attention_group_short_id_sequences (\n             product_id  TEXT PRIMARY KEY REFERENCES products(id),\n             next_value  INTEGER NOT NULL DEFAULT 1\n         )"]
["table","attention_groups","attention_groups","CREATE TABLE attention_groups (\n             id                         TEXT PRIMARY KEY,\n             product_id                 TEXT NOT NULL REFERENCES products(id),\n             short_id                   INTEGER,\n             kind                       TEXT NOT NULL,\n             association_project_id     TEXT REFERENCES projects(id),\n             association_task_id        TEXT REFERENCES tasks(id),\n             source_kind                TEXT NOT NULL,\n             source_task_id             TEXT,\n             source_run_id              TEXT,\n             source_doc_path            TEXT,\n             source_doc_repo_remote_url TEXT,\n             source_doc_branch          TEXT,\n             grouping_key               TEXT NOT NULL,\n             generation                 INTEGER NOT NULL DEFAULT 0,\n             state                      TEXT NOT NULL DEFAULT 'open',\n             produced_artifact_kind     TEXT,\n             produced_artifact_ref      TEXT,\n             created_at                 TEXT NOT NULL,\n             actioned_at                TEXT,\n             dismissed_at               TEXT, dismissed_reason TEXT,\n             CHECK (\n                 (association_project_id IS NOT NULL AND association_task_id IS NULL)\n                 OR (association_project_id IS NULL  AND association_task_id IS NOT NULL)\n             )\n         )"]
["table","attention_merges","attention_merges","CREATE TABLE attention_merges (\n             id                      TEXT PRIMARY KEY,\n             canonical_attention_id  TEXT REFERENCES attentions(id),\n             canonical_work_item_id  TEXT,\n             product_id              TEXT NOT NULL,\n             trigger                 TEXT NOT NULL,\n             duplicate_attention_id  TEXT,\n             candidate_summary       TEXT NOT NULL,\n             candidate_source        TEXT,\n             model                   TEXT NOT NULL,\n             decision_rationale      TEXT,\n             edits_applied           TEXT,\n             created_at              TEXT NOT NULL\n         )"]
["table","attentions","attentions","CREATE TABLE attentions (\n             id                  TEXT PRIMARY KEY,\n             group_id            TEXT NOT NULL\n                                     REFERENCES attention_groups(id) ON DELETE CASCADE,\n             ordinal             INTEGER NOT NULL,\n             source_anchor       TEXT,\n             answer_state        TEXT NOT NULL DEFAULT 'open',\n             created_at          TEXT NOT NULL,\n             answered_at         TEXT,\n             question_type       TEXT,\n             prompt_text         TEXT,\n             choice_options      TEXT,\n             answer              TEXT,\n             proposed_name       TEXT,\n             proposed_description TEXT,\n             proposed_effort     TEXT,\n             proposed_work_kind  TEXT,\n             rationale           TEXT,\n             confidence_source   TEXT NOT NULL DEFAULT 'structured'\n         , score INTEGER NOT NULL DEFAULT 1, merged_into_attention_id TEXT, linked_work_item_id TEXT, source_proposal_id TEXT, answer_actor TEXT NOT NULL DEFAULT 'human')"]
["table","auto_merge_control_epoch","auto_merge_control_epoch","CREATE TABLE auto_merge_control_epoch (\n    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),\n    epoch     INTEGER NOT NULL\n)"]
["table","auto_merge_controls","auto_merge_controls","CREATE TABLE auto_merge_controls (\n    id          TEXT PRIMARY KEY,\n    scope_kind  TEXT NOT NULL CHECK (scope_kind IN ('pr_veto', 'repo_incident_hold')),\n    scope_key   TEXT NOT NULL,\n    generation  INTEGER NOT NULL,\n    active      INTEGER NOT NULL DEFAULT 1,\n    actor       TEXT NOT NULL,\n    reason      TEXT,\n    created_at  TEXT NOT NULL,\n    cleared_at  TEXT,\n    cleared_by  TEXT\n)"]
["table","auto_merge_current","auto_merge_current","CREATE TABLE auto_merge_current (\n    pr_url               TEXT PRIMARY KEY,\n    decision_id          TEXT NOT NULL REFERENCES auto_merge_decisions(id),\n    work_item_id         TEXT NOT NULL,\n    status               TEXT NOT NULL,\n    evidence_generation  INTEGER NOT NULL,\n    policy_digest        TEXT NOT NULL,\n    head_sha             TEXT NOT NULL,\n    intent_id            TEXT,\n    updated_at           TEXT NOT NULL\n)"]
["table","auto_merge_decision_lifecycle","auto_merge_decision_lifecycle","CREATE TABLE auto_merge_decision_lifecycle (\n    id           INTEGER PRIMARY KEY AUTOINCREMENT,\n    decision_id  TEXT NOT NULL REFERENCES auto_merge_decisions(id),\n    event        TEXT NOT NULL,\n    at           TEXT NOT NULL,\n    reason       TEXT,\n    intent_id    TEXT,\n    detail       TEXT\n)"]
["table","auto_merge_decisions","auto_merge_decisions","CREATE TABLE auto_merge_decisions (\n    id                      TEXT PRIMARY KEY,\n    work_item_id            TEXT NOT NULL,\n    pr_url                  TEXT NOT NULL,\n    head_sha                TEXT NOT NULL,\n    base_sha                TEXT,\n    diff_digest             TEXT,\n    policy_version          TEXT NOT NULL,\n    policy_digest           TEXT NOT NULL,\n    policy_bytes            TEXT NOT NULL,\n    criterion_results_json  TEXT NOT NULL,\n    verdict                 TEXT NOT NULL CHECK (verdict IN ('propose', 'decline', 'abstain')),\n    category                TEXT,\n    reason                  TEXT,\n    evidence_refs_json      TEXT,\n    evaluator_session_id    TEXT,\n    evaluator_model         TEXT,\n    prompt_version          TEXT,\n    assessed_at             TEXT NOT NULL,\n    mode                    TEXT NOT NULL CHECK (mode IN ('observe', 'enforce')),\n    evidence_generation     INTEGER NOT NULL,\n    created_at              TEXT NOT NULL\n)"]
["table","automation_dedup_suppressions","automation_dedup_suppressions","CREATE TABLE automation_dedup_suppressions (\n             id                 TEXT PRIMARY KEY,\n             automation_id      TEXT NOT NULL REFERENCES automations(id),\n             surviving_task_id  TEXT NOT NULL REFERENCES tasks(id),\n             attempted_name     TEXT NOT NULL,\n             matched_on         TEXT NOT NULL,\n             match_key          TEXT NOT NULL,\n             created_at         TEXT NOT NULL\n         )"]
["table","automation_runs","automation_runs","CREATE TABLE automation_runs (\n             id                   TEXT PRIMARY KEY,\n             automation_id        TEXT NOT NULL REFERENCES automations(id),\n             scheduled_for        TEXT NOT NULL,\n             started_at           TEXT NOT NULL,\n             finished_at          TEXT,\n             triage_execution_id  TEXT,\n             outcome              TEXT NOT NULL,\n             produced_task_id     TEXT REFERENCES tasks(id),\n             detail               TEXT\n         , first_attempted_at TEXT)"]
["table","automation_short_id_sequences","automation_short_id_sequences","CREATE TABLE automation_short_id_sequences (\n             product_id  TEXT PRIMARY KEY REFERENCES products(id),\n             next_value  INTEGER NOT NULL DEFAULT 1\n         )"]
["table","automations","automations","CREATE TABLE automations (\n             id                    TEXT PRIMARY KEY,\n             short_id              INTEGER,\n             product_id            TEXT NOT NULL REFERENCES products(id),\n             name                  TEXT NOT NULL,\n             repo_remote_url       TEXT,\n             trigger_kind          TEXT NOT NULL,\n             trigger_config        TEXT NOT NULL,\n             standing_instruction  TEXT NOT NULL,\n             open_task_limit       INTEGER NOT NULL DEFAULT 1,\n             catch_up_window_secs  INTEGER,\n             enabled               INTEGER NOT NULL DEFAULT 1,\n             created_via           TEXT NOT NULL DEFAULT 'unknown',\n             created_at            TEXT NOT NULL,\n             updated_at            TEXT NOT NULL,\n             last_fired_at         TEXT,\n             last_outcome          TEXT,\n             next_due_at           TEXT\n         )"]
["table","board_changes","board_changes","CREATE TABLE board_changes (\n            sequence INTEGER PRIMARY KEY AUTOINCREMENT,\n            item_id TEXT,\n            source TEXT NOT NULL\n         )"]
["table","board_review_epoch","board_review_epoch","CREATE TABLE board_review_epoch (\n         work_item_id TEXT PRIMARY KEY NOT NULL,\n         epoch INTEGER NOT NULL\n     ) WITHOUT ROWID"]
["table","board_runtime_epoch","board_runtime_epoch","CREATE TABLE board_runtime_epoch (\n         work_item_id TEXT PRIMARY KEY NOT NULL,\n         epoch INTEGER NOT NULL\n     ) WITHOUT ROWID"]
["table","boothby_actions","boothby_actions","CREATE TABLE boothby_actions (\n             id            TEXT PRIMARY KEY,\n             -- NOT NULL per the design: an action is always part of a pass.\n             -- ON DELETE CASCADE so the retention prune of old passes takes\n             -- their journal detail with them (design §Retention).\n             pass_id       TEXT NOT NULL REFERENCES boothby_passes(id) ON DELETE CASCADE,\n             -- Ordinal within the pass; `(pass_id, seq)` is the read order.\n             seq           INTEGER NOT NULL,\n             -- Catalogue slug, e.g. 'close_stale_task'. Supplied by the\n             -- executor's verb catalogue (task 2), not inferred here: the\n             -- mutation layer sees a column delta, never the intent behind\n             -- it, and a guessed verb in an audit trail is worse than none.\n             verb          TEXT NOT NULL,\n             -- task | project | attention | attention_item | execution |\n             -- lease | workspace | file | issue. Unconstrained: the\n             -- operational verbs (task 9) target kinds that are not WorkDb\n             -- rows at all, and the catalogue is the authority on the set.\n             target_kind   TEXT NOT NULL,\n             target_id     TEXT NOT NULL,\n             -- JSON: the verb's inputs.\n             params        TEXT,\n             -- Agent-supplied one-liner, required by the design — an\n             -- unexplained autonomous mutation is exactly what the journal\n             -- exists to prevent.\n             rationale     TEXT NOT NULL,\n             -- JSON of the mutated fields before / after. Restricted to the\n             -- columns the mutation actually touched, so replaying\n             -- `pre_image` reverts exactly what Boothby changed and cannot\n             -- clobber a column another writer has moved since. `pre_image`\n             -- is NULL for I-class (irreversible) actions, which journal\n             -- `params` + evidence instead.\n             pre_image     TEXT,\n             -- Also the undo conflict check: undo compares the row's\n             -- current state against this before restoring `pre_image`.\n             post_image    TEXT,\n             reversibility TEXT NOT NULL\n                               CHECK (reversibility IN ('reversible', 'semi', 'irreversible')),\n             undo_state    TEXT NOT NULL DEFAULT 'none'\n                               CHECK (undo_state IN ('none', 'undoable', 'undone', 'expired', 'conflicted')),\n             undone_at     TEXT,\n             -- Undo is human-only; the Boothby session has no undo verb, so\n             -- it cannot launder its own mistakes.\n             undone_by     TEXT,\n             created_at    TEXT NOT NULL\n         )"]
["table","boothby_cursors","boothby_cursors","CREATE TABLE boothby_cursors (\n             -- e.g. 'engine-trace', 'dispatch-events', 'transcript:<session>'.\n             source     TEXT PRIMARY KEY,\n             -- JSON: segment/offset or timestamp high-water mark.\n             position   TEXT NOT NULL,\n             updated_at TEXT NOT NULL\n         )"]
["table","boothby_findings","boothby_findings","CREATE TABLE boothby_findings (\n             id                TEXT PRIMARY KEY,\n             -- Content-derived dedup key, and the memory that makes 'this\n             -- has happened 40 times' legible without a GROUP BY over\n             -- history. Also what a human veto suppresses.\n             fingerprint       TEXT NOT NULL UNIQUE,\n             kind              TEXT NOT NULL\n                                   CHECK (kind IN ('error', 'anomaly', 'perf', 'friction', 'taxonomy')),\n             -- JSON refs: log span / transcript span / row ids.\n             subject           TEXT NOT NULL,\n             first_seen        TEXT NOT NULL,\n             last_seen         TEXT NOT NULL,\n             occurrences       INTEGER NOT NULL DEFAULT 1 CHECK (occurrences >= 1),\n             status            TEXT NOT NULL\n                                   CHECK (status IN ('open', 'filed', 'resolved', 'suppressed')),\n             filed_kind        TEXT CHECK (filed_kind IS NULL OR filed_kind IN ('chore', 'github_issue')),\n             -- Task id or issue URL, per `filed_kind`.\n             filed_ref         TEXT,\n             suppressed_reason TEXT\n         )"]
["table","boothby_passes","boothby_passes","CREATE TABLE boothby_passes (\n             id              TEXT PRIMARY KEY,\n             -- 'schedule' | 'event:<name>' | 'manual'. Left unconstrained\n             -- past the documented shapes: the event name is open-ended, so\n             -- a CHECK here would reject triggers the design allows.\n             trigger         TEXT NOT NULL,\n             started_at      TEXT NOT NULL,\n             -- NULL while the pass is in flight; set with `outcome`.\n             finished_at     TEXT,\n             outcome         TEXT\n                                 CHECK (outcome IS NULL OR outcome IN\n                                     ('completed', 'nothing_to_do', 'timed_out', 'failed', 'capped')),\n             actions_count   INTEGER NOT NULL DEFAULT 0,\n             proposals_count INTEGER NOT NULL DEFAULT 0,\n             findings_count  INTEGER NOT NULL DEFAULT 0,\n             -- Agent-authored, written by the `pass-summary` verb.\n             summary         TEXT,\n             session_id      TEXT,\n             transcript_path TEXT,\n             -- A pass is finished exactly when it has an outcome. Without\n             -- this a crashed pass could sit in flight forever holding an\n             -- outcome, or report `completed` with no end time.\n             CHECK ((outcome IS NULL) = (finished_at IS NULL))\n         )"]
["table","candidate_origins","candidate_origins","CREATE TABLE candidate_origins (\n            candidate_id TEXT NOT NULL REFERENCES candidate_tasks(id),\n            source_key TEXT NOT NULL UNIQUE,\n            work_item_id TEXT NOT NULL,\n            chain_root_id TEXT NOT NULL,\n            pr_url TEXT,\n            rationale TEXT NOT NULL,\n            created_at TEXT NOT NULL,\n            PRIMARY KEY(candidate_id, source_key)\n        )"]
["table","candidate_reviews","candidate_reviews","CREATE TABLE candidate_reviews (\n            candidate_id TEXT PRIMARY KEY REFERENCES candidate_tasks(id),\n            event_id TEXT UNIQUE REFERENCES gatekeeper_events(id),\n            verdict TEXT CHECK (verdict IN ('KEEP', 'REJECT', 'RAISE')),\n            reason TEXT,\n            decided_at TEXT,\n            attempts INTEGER NOT NULL DEFAULT 0,\n            owner_decision TEXT CHECK (owner_decision IN ('YES', 'NO', 'DISMISSED')),\n            stalled_at TEXT\n         )"]
["table","candidate_tasks","candidate_tasks","CREATE TABLE candidate_tasks (\n            id TEXT PRIMARY KEY,\n            product_id TEXT NOT NULL REFERENCES products(id),\n            project_id TEXT REFERENCES projects(id),\n            name TEXT NOT NULL,\n            description TEXT NOT NULL,\n            rationale TEXT NOT NULL CHECK(length(trim(rationale)) > 0),\n            effort TEXT,\n            work_kind TEXT,\n            state TEXT NOT NULL DEFAULT 'unreviewed'\n                CHECK(state IN ('unreviewed', 'kept', 'rejected', 'accepted')),\n            rejection_reason TEXT,\n            accepted_task_id TEXT REFERENCES tasks(id),\n            created_at TEXT NOT NULL,\n            updated_at TEXT NOT NULL,\n            rejected_at TEXT, closure_reason TEXT\n                 CHECK(closure_reason IN ('duplicate_task', 'origins_deleted', 'product_archived')), duplicate_task_id TEXT REFERENCES tasks(id), owner_final INTEGER NOT NULL DEFAULT 0 CHECK (owner_final IN (0, 1)),\n            CHECK((state = 'accepted') = (accepted_task_id IS NOT NULL))\n        )"]
["table","ci_coordinator_extra_attempts","ci_coordinator_extra_attempts","CREATE TABLE ci_coordinator_extra_attempts (\n            id                  TEXT PRIMARY KEY,\n            product_id          TEXT NOT NULL,\n            work_item_id        TEXT NOT NULL,\n            pr_url              TEXT NOT NULL,\n            head_sha            TEXT NOT NULL,\n            gatekeeper_event_id TEXT NOT NULL,\n            granted             INTEGER NOT NULL,\n            focus               TEXT,\n            reason              TEXT NOT NULL,\n            consumed_attempt_id TEXT,\n            created_at          TEXT NOT NULL,\n            UNIQUE (work_item_id, pr_url, head_sha)\n        )"]
["table","ci_failure_classifications","ci_failure_classifications","CREATE TABLE ci_failure_classifications (\n            id                  TEXT PRIMARY KEY,\n            product_id          TEXT NOT NULL,\n            work_item_id        TEXT NOT NULL,\n            pr_url              TEXT NOT NULL,\n            head_sha            TEXT NOT NULL,\n            check_name          TEXT NOT NULL,\n            build_id            TEXT,\n            job_id              TEXT NOT NULL,\n            host                TEXT,\n            verdict             TEXT NOT NULL,\n            decision            TEXT NOT NULL,\n            matched_signature   TEXT,\n            signal_label        TEXT,\n            log_excerpt         TEXT,\n            retry_job_id        TEXT,\n            retry_source_job_id TEXT,\n            prior_host          TEXT,\n            retry_host          TEXT,\n            retry_requested     INTEGER NOT NULL DEFAULT 0,\n            same_host_retry     INTEGER NOT NULL DEFAULT 0,\n            refunded_attempt_id TEXT,\n            provider_url        TEXT,\n            created_at          TEXT NOT NULL,\n            UNIQUE (work_item_id, head_sha, job_id)\n        )"]
["table","ci_failure_suppressions","ci_failure_suppressions","CREATE TABLE ci_failure_suppressions (\n             work_item_id  TEXT NOT NULL,\n             head_sha      TEXT NOT NULL,\n             created_at    TEXT NOT NULL,\n             PRIMARY KEY (work_item_id, head_sha)\n         )"]
["table","ci_head_first_observations","ci_head_first_observations","CREATE TABLE ci_head_first_observations (\n            work_item_id      TEXT NOT NULL,\n            head_sha          TEXT NOT NULL,\n            ci_result         TEXT,\n            ci_in_flight      INTEGER NOT NULL DEFAULT 0,\n            updated_at        TEXT NOT NULL,\n            PRIMARY KEY (work_item_id, head_sha)\n         )"]
["table","ci_inflight_observations","ci_inflight_observations","CREATE TABLE ci_inflight_observations (\n             work_item_id        TEXT NOT NULL,\n             head_sha            TEXT NOT NULL,\n             first_observed_at   TEXT NOT NULL,\n             alert_level_emitted TEXT NOT NULL DEFAULT 'none',\n             PRIMARY KEY (work_item_id, head_sha)\n         )"]
["table","ci_main_red_waits","ci_main_red_waits","CREATE TABLE ci_main_red_waits (\n            id                      TEXT PRIMARY KEY,\n            work_item_id            TEXT NOT NULL,\n            parent_work_item_id     TEXT NOT NULL,\n            revision_task_id        TEXT,\n            remediation_attempt_id  TEXT,\n            repo_slug               TEXT NOT NULL,\n            check_name              TEXT NOT NULL,\n            claimed_main_sha        TEXT NOT NULL,\n            failing_main_sha        TEXT NOT NULL,\n            failing_main_build_url  TEXT,\n            status                  TEXT NOT NULL DEFAULT 'waiting',\n            created_at              TEXT NOT NULL,\n            updated_at              TEXT NOT NULL,\n            resolved_at             TEXT,\n            resolved_main_sha       TEXT,\n            resolved_main_build_url TEXT,\n            resume_execution_id     TEXT,\n            probe_error_count       INTEGER NOT NULL DEFAULT 0,\n            unreadable_since        TEXT\n         )"]
["table","ci_merge_rebases","ci_merge_rebases","CREATE TABLE ci_merge_rebases (\n            work_item_id     TEXT PRIMARY KEY,\n            pr_url           TEXT NOT NULL,\n            base_branch      TEXT NOT NULL,\n            head_sha_before  TEXT,\n            rebased_head_sha TEXT,\n            created_at       TEXT NOT NULL\n         )"]
["table","ci_remediations","ci_remediations","CREATE TABLE \"ci_remediations\" (\n             id                  TEXT PRIMARY KEY,\n             product_id          TEXT NOT NULL,\n             work_item_id        TEXT NOT NULL,\n             pr_url              TEXT NOT NULL,\n             pr_number           INTEGER NOT NULL,\n             head_branch         TEXT NOT NULL,\n             head_sha_at_trigger TEXT NOT NULL,\n             head_sha_after      TEXT,\n             attempt_kind        TEXT NOT NULL,\n             consumes_budget     INTEGER NOT NULL,\n             failed_checks       TEXT NOT NULL,\n             triage_class        TEXT,\n             log_excerpt         TEXT,\n             status              TEXT NOT NULL,\n             failure_reason      TEXT,\n             cube_lease_id       TEXT,\n             cube_workspace_id   TEXT,\n             worker_id           TEXT,\n             created_at          TEXT NOT NULL,\n             started_at          TEXT,\n             finished_at         TEXT, failure_kind TEXT NOT NULL DEFAULT 'pr_branch_ci', before_commit_sha TEXT, revision_task_id TEXT, queue_base_sha TEXT, requeue_enqueued_at INTEGER, failure_check TEXT NOT NULL DEFAULT '', failure_detail TEXT, human_granted INTEGER NOT NULL DEFAULT 0,\n             UNIQUE (work_item_id, head_sha_at_trigger, attempt_kind, failure_check)\n         )"]
["table","ci_repair_outcomes","ci_repair_outcomes","CREATE TABLE ci_repair_outcomes (\n            attempt_id        TEXT PRIMARY KEY,\n            work_item_id      TEXT NOT NULL,\n            revision_task_id  TEXT,\n            attempt_kind      TEXT NOT NULL,\n            exclusion         TEXT,\n            original_head     TEXT,\n            repair_head       TEXT,\n            ci_result         TEXT,\n            ci_in_flight      INTEGER NOT NULL DEFAULT 0,\n            bandaid           TEXT NOT NULL,\n            elapsed_ms        INTEGER,\n            created_at        TEXT NOT NULL,\n            updated_at        TEXT NOT NULL\n         )"]
["table","comment_thread_entries","comment_thread_entries","CREATE TABLE comment_thread_entries (\n             id                   TEXT PRIMARY KEY,\n             comment_id           TEXT NOT NULL REFERENCES work_comments(id),\n             entry_kind           TEXT NOT NULL,\n             author               TEXT NOT NULL,\n             body                 TEXT NOT NULL,\n             revise_task_id       TEXT,\n             answer_agent_run_id  TEXT REFERENCES answer_agent_runs(id),\n             created_at           TEXT NOT NULL\n         , proposed_edit TEXT)"]
["table","conflict_resolutions","conflict_resolutions","CREATE TABLE \"conflict_resolutions\" (\n             id                  TEXT PRIMARY KEY,\n             product_id          TEXT NOT NULL,\n             work_item_id        TEXT NOT NULL,\n             pr_url              TEXT NOT NULL,\n             pr_number           INTEGER NOT NULL,\n             head_branch         TEXT NOT NULL,\n             base_branch         TEXT NOT NULL,\n             base_sha_at_trigger TEXT,\n             head_sha_before     TEXT,\n             head_sha_after      TEXT,\n             status              TEXT NOT NULL,\n             failure_reason      TEXT,\n             cube_lease_id       TEXT,\n             cube_workspace_id   TEXT,\n             worker_id           TEXT,\n             conflict_diagnosis  TEXT,\n             created_at          TEXT NOT NULL,\n             started_at          TEXT,\n             finished_at         TEXT,\n             revision_task_id    TEXT, event_source TEXT NOT NULL DEFAULT 'review_watch', conflict_class TEXT, resolved_by_rung INTEGER, mechanical_rung_in_flight INTEGER, mismatch_evidence_json TEXT, mismatch_exit_barred INTEGER NOT NULL DEFAULT 0, workspace_resumes INTEGER NOT NULL DEFAULT 0, workspace_failure_host TEXT, workspace_resume_context TEXT, workspace_failure_consumed INTEGER NOT NULL DEFAULT 0, rung1_lease_failures INTEGER NOT NULL DEFAULT 0, deferral_arm TEXT, deferral_end_reason TEXT, ladder_outcomes TEXT, ladder_reason TEXT, observed_base_sha TEXT, declared_blocker TEXT,\n             UNIQUE (work_item_id, base_sha_at_trigger, head_sha_before)\n         )"]
["table","coordinator_history_fts","coordinator_history_fts","CREATE VIRTUAL TABLE coordinator_history_fts USING fts5(\n            item_uid UNINDEXED,\n            turn_uid UNINDEXED,\n            searchable_text\n        )"]
["table","coordinator_history_fts_config","coordinator_history_fts_config","CREATE TABLE 'coordinator_history_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID"]
["table","coordinator_history_fts_content","coordinator_history_fts_content","CREATE TABLE 'coordinator_history_fts_content'(id INTEGER PRIMARY KEY, c0, c1, c2)"]
["table","coordinator_history_fts_data","coordinator_history_fts_data","CREATE TABLE 'coordinator_history_fts_data'(id INTEGER PRIMARY KEY, block BLOB)"]
["table","coordinator_history_fts_docsize","coordinator_history_fts_docsize","CREATE TABLE 'coordinator_history_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)"]
["table","coordinator_history_fts_idx","coordinator_history_fts_idx","CREATE TABLE 'coordinator_history_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID"]
["table","coordinator_history_items","coordinator_history_items","CREATE TABLE coordinator_history_items (\n            item_uid        TEXT PRIMARY KEY,\n            session_id      TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,\n            turn_uid        TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,\n            item_id         TEXT NOT NULL,\n            item_seq        INTEGER NOT NULL,\n            created_at      INTEGER NOT NULL,\n            item_kind       TEXT NOT NULL,\n            item_json       TEXT NOT NULL\n        )"]
["table","coordinator_history_sessions","coordinator_history_sessions","CREATE TABLE coordinator_history_sessions (\n            session_id          TEXT PRIMARY KEY,\n            source_kind         TEXT NOT NULL,\n            generation_id       TEXT UNIQUE,\n            provider_session_id TEXT,\n            driver              TEXT NOT NULL,\n            spawn_token         TEXT,\n            start_reason        TEXT,\n            handoff_write_id    TEXT,\n            source_key          TEXT NOT NULL UNIQUE,\n            started_at          INTEGER NOT NULL,\n            ended_at            INTEGER\n        )"]
["table","coordinator_history_turn_products","coordinator_history_turn_products","CREATE TABLE coordinator_history_turn_products (\n            turn_uid    TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,\n            product_id  TEXT NOT NULL REFERENCES products(id),\n            PRIMARY KEY (turn_uid, product_id)\n        )"]
["table","coordinator_history_turns","coordinator_history_turns","CREATE TABLE coordinator_history_turns (\n            turn_uid                 TEXT PRIMARY KEY,\n            session_id               TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,\n            turn_seq                 INTEGER NOT NULL,\n            primary_product_id       TEXT REFERENCES products(id),\n            product_source           TEXT NOT NULL,\n            compaction_before        INTEGER NOT NULL DEFAULT 0,\n            latent_work_items_json   TEXT NOT NULL DEFAULT '[]',\n            referenced_entities_json TEXT NOT NULL DEFAULT '[]',\n            owner_excerpt            TEXT NOT NULL DEFAULT '',\n            reply_excerpt            TEXT NOT NULL DEFAULT '',\n            started_at               INTEGER NOT NULL,\n            ended_at                 INTEGER NOT NULL\n        )"]
["table","coordinator_thread_agent_activity","coordinator_thread_agent_activity","CREATE TABLE coordinator_thread_agent_activity (\n            thread_id TEXT PRIMARY KEY REFERENCES coordinator_threads(id) ON DELETE CASCADE,\n            status_line TEXT NOT NULL\n         )"]
["table","coordinator_thread_items","coordinator_thread_items","CREATE TABLE coordinator_thread_items (\n            thread_id      TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,\n            item_uid       TEXT NOT NULL REFERENCES coordinator_history_items(item_uid) ON DELETE CASCADE,\n            turn_uid       TEXT REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,\n            tag_source     TEXT NOT NULL,\n            created_at     INTEGER NOT NULL,\n            PRIMARY KEY (thread_id, item_uid)\n        )"]
["table","coordinator_thread_links","coordinator_thread_links","CREATE TABLE coordinator_thread_links (\n            thread_id    TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,\n            target_kind  TEXT NOT NULL,\n            target_id    TEXT NOT NULL,\n            product_id   TEXT,\n            created_at   INTEGER NOT NULL,\n            PRIMARY KEY (thread_id, target_kind, target_id)\n        )"]
["table","coordinator_thread_notices","coordinator_thread_notices","CREATE TABLE coordinator_thread_notices (\n            id TEXT PRIMARY KEY, text TEXT NOT NULL, thread_ids TEXT NOT NULL,\n            item_uid TEXT, created_at INTEGER NOT NULL\n         )"]
["table","coordinator_thread_products","coordinator_thread_products","CREATE TABLE coordinator_thread_products (\n            thread_id   TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,\n            product_id  TEXT NOT NULL REFERENCES products(id),\n            added_at    INTEGER NOT NULL,\n            PRIMARY KEY (thread_id, product_id)\n        )"]
["table","coordinator_thread_rpc_observations","coordinator_thread_rpc_observations","CREATE TABLE coordinator_thread_rpc_observations (\n            generation TEXT NOT NULL, turn_id TEXT NOT NULL, target_id TEXT NOT NULL,\n            operation TEXT NOT NULL, started INTEGER NOT NULL,\n            PRIMARY KEY(generation,turn_id,target_id,operation)\n         )"]
["table","coordinator_thread_work_states","coordinator_thread_work_states","CREATE TABLE coordinator_thread_work_states (\n            target_id TEXT PRIMARY KEY, state TEXT NOT NULL, revision INTEGER NOT NULL\n         )"]
["table","coordinator_threads","coordinator_threads","CREATE TABLE coordinator_threads (\n            id                  TEXT PRIMARY KEY,\n            primary_product_id  TEXT NOT NULL REFERENCES products(id),\n            product_source      TEXT NOT NULL,\n            title               TEXT NOT NULL,\n            title_source        TEXT NOT NULL,\n            status_line         TEXT NOT NULL DEFAULT '',\n            status              TEXT NOT NULL CHECK (status IN ('active','reported','resolved','closed','expired')),\n            creation_trigger    TEXT NOT NULL,\n            primary_project_id  TEXT REFERENCES projects(id),\n            session_mode        TEXT NOT NULL DEFAULT 'tagged' CHECK (session_mode IN ('tagged','forked')),\n            fork_generation_id  TEXT,\n            pending_notice_text TEXT,\n            created_at          INTEGER NOT NULL,\n            updated_at          INTEGER NOT NULL,\n            last_activity_at    INTEGER NOT NULL,\n            reported_at         INTEGER,\n            last_seen_at        INTEGER,\n            unrelated_turns_since_report INTEGER NOT NULL DEFAULT 0,\n            closed_at           INTEGER,\n            close_reason        TEXT\n        )"]
["table","coordinator_usage_capture_state","coordinator_usage_capture_state","CREATE TABLE coordinator_usage_capture_state (\n        session_id TEXT PRIMARY KEY, gap TEXT, legacy_slices TEXT, spawn_token TEXT, launched_model TEXT, source TEXT, driver TEXT, host_id TEXT, experiment_arms TEXT, kind TEXT NOT NULL DEFAULT 'coordinator', effort_value TEXT, effort_source TEXT)"]
["table","coordinator_usage_facts","coordinator_usage_facts","CREATE TABLE \"coordinator_usage_facts\" (\n                 session_id TEXT NOT NULL,\n                 fact_id TEXT NOT NULL,\n                 bucket_start_epoch_s INTEGER NOT NULL,\n                 model_key TEXT NOT NULL,\n                 model TEXT,\n                 assistant_message_id TEXT,\n                 first_event_at INTEGER NOT NULL,\n                 last_event_at INTEGER NOT NULL,\n                 input_tokens INTEGER,\n                 output_tokens INTEGER,\n                 cache_creation_tokens INTEGER,\n                 cache_creation_5m_tokens INTEGER,\n                 cache_creation_1h_tokens INTEGER,\n                 cache_read_tokens INTEGER,\n                 rounds INTEGER,\n                 agent_active_ms INTEGER,\n                 usage_unavailable TEXT,\n                 source_missing INTEGER NOT NULL DEFAULT 0, peak_context_tokens INTEGER, compactions INTEGER, inbound_turns INTEGER, context_unknown INTEGER NOT NULL DEFAULT 0,\n                 PRIMARY KEY (session_id, fact_id)\n             )"]
["table","coordinator_usage_slices","coordinator_usage_slices","CREATE TABLE coordinator_usage_slices (\n             id TEXT NOT NULL UNIQUE,\n             session_id TEXT NOT NULL,\n             spawn_token TEXT,\n             source TEXT NOT NULL,\n             driver TEXT,\n             launched_model TEXT,\n             host_id TEXT NOT NULL DEFAULT 'local',\n             status TEXT NOT NULL DEFAULT 'active',\n             bucket_start_epoch_s INTEGER NOT NULL,\n             first_event_at INTEGER NOT NULL,\n             last_event_at INTEGER NOT NULL,\n             model_key TEXT NOT NULL,\n             model TEXT,\n             input_tokens INTEGER,\n             output_tokens INTEGER,\n             cache_creation_tokens INTEGER,\n             cache_creation_5m_tokens INTEGER,\n             cache_creation_1h_tokens INTEGER,\n             cache_read_tokens INTEGER,\n             rounds INTEGER,\n             agent_active_ms INTEGER,\n             usage_unavailable TEXT,\n             updated_at INTEGER NOT NULL, peak_context_tokens INTEGER, compactions INTEGER, inbound_turns INTEGER, experiment_arms TEXT, kind TEXT NOT NULL DEFAULT 'coordinator', effort_value TEXT, effort_source TEXT,\n             PRIMARY KEY (session_id, bucket_start_epoch_s, model_key)\n         )"]
["table","critical_request_changes","critical_request_changes","CREATE TABLE critical_request_changes (\n            request_id TEXT NOT NULL REFERENCES critical_requests(id),\n            work_item_id TEXT NOT NULL, previous_priority TEXT NOT NULL,\n            PRIMARY KEY(request_id, work_item_id)\n        )"]
["table","critical_requests","critical_requests","CREATE TABLE critical_requests (\n            id TEXT PRIMARY KEY, items TEXT NOT NULL, ask TEXT NOT NULL,\n            expires_at INTEGER NOT NULL, resolved_at TEXT, confirmed_by TEXT\n        )"]
["table","decision_short_id_sequences","decision_short_id_sequences","CREATE TABLE decision_short_id_sequences (\n             product_id TEXT PRIMARY KEY,\n             next_value INTEGER NOT NULL\n         )"]
["table","deferred_scope_owner_decisions","deferred_scope_owner_decisions","CREATE TABLE deferred_scope_owner_decisions (\n            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,\n            proposal_id TEXT NOT NULL,\n            execution_id TEXT NOT NULL,\n            source_task_id TEXT NOT NULL REFERENCES tasks(id),\n            origin_task_id TEXT NOT NULL REFERENCES tasks(id),\n            marker_line TEXT NOT NULL,\n            summary TEXT NOT NULL,\n            reason TEXT NOT NULL,\n            deferred_count INTEGER,\n            target_count INTEGER,\n            requirement_revised INTEGER NOT NULL DEFAULT 0,\n            owner_choice TEXT,\n            followup_task_id TEXT REFERENCES tasks(id),\n            extra_scopes_json TEXT NOT NULL DEFAULT '[]',\n            decided_at TEXT,\n            created_at TEXT NOT NULL\n        )"]
["table","deferred_scope_reviews","deferred_scope_reviews","CREATE TABLE deferred_scope_reviews (\n            task_id TEXT PRIMARY KEY REFERENCES tasks(id),\n            origin_id TEXT NOT NULL REFERENCES tasks(id),\n            marker TEXT NOT NULL,\n            event_id TEXT UNIQUE REFERENCES gatekeeper_events(id),\n            verdict TEXT CHECK (verdict IN ('START', 'KEEP', 'REJECT', 'RAISE')),\n            reason TEXT,\n            decided_at TEXT\n         , attempts INTEGER NOT NULL DEFAULT 0, owner_decision TEXT CHECK (owner_decision IN ('YES', 'NO')))"]
["table","dependency_cycle_members","dependency_cycle_members","CREATE TABLE dependency_cycle_members (\n    work_item_id TEXT PRIMARY KEY NOT NULL\n)"]
["table","dispatch_start_failures","dispatch_start_failures","CREATE TABLE dispatch_start_failures (\n                        id TEXT PRIMARY KEY, execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n                        happened_at TEXT NOT NULL, error_text TEXT NOT NULL)"]
["table","driver_quota_snapshot_windows","driver_quota_snapshot_windows","CREATE TABLE driver_quota_snapshot_windows (\n             sample_id           INTEGER NOT NULL REFERENCES driver_quota_snapshots(id) ON DELETE CASCADE,\n             ordinal             INTEGER NOT NULL,\n             limit_id            TEXT    NOT NULL,\n             label               TEXT    NOT NULL,\n             model_group         TEXT,\n             applies_to_dispatch INTEGER NOT NULL,\n             used_percent        REAL    NOT NULL,\n             window_kind         TEXT    NOT NULL,\n             window_minutes      INTEGER,\n             resets_at_epoch_s   INTEGER,\n             resets_at_text      TEXT,\n             source              TEXT    NOT NULL, is_summary INTEGER NOT NULL DEFAULT 0, covers_all_models INTEGER NOT NULL DEFAULT 0,\n             PRIMARY KEY (sample_id, ordinal)\n         ) WITHOUT ROWID"]
["table","driver_quota_snapshots","driver_quota_snapshots","CREATE TABLE driver_quota_snapshots (\n             id                   INTEGER PRIMARY KEY AUTOINCREMENT,\n             driver               TEXT    NOT NULL,\n             observed_at_epoch_s  INTEGER NOT NULL,\n             state                TEXT    NOT NULL,\n             used_percent         REAL,\n             window_kind          TEXT,\n             window_minutes       INTEGER,\n             resets_at_epoch_s    INTEGER,\n             resets_at_text       TEXT,\n             source               TEXT,\n             failure_kind         TEXT,\n             failure_reason       TEXT\n         , credit_state TEXT)"]
["table","driver_quota_token_capture_runs","driver_quota_token_capture_runs","CREATE TABLE driver_quota_token_capture_runs (\n             sample_id                INTEGER NOT NULL REFERENCES driver_quota_token_captures(sample_id) ON DELETE CASCADE,\n             run_id                   TEXT    NOT NULL,\n             input_tokens             INTEGER,\n             output_tokens            INTEGER,\n             cache_creation_tokens    INTEGER,\n             cache_creation_5m_tokens INTEGER,\n             cache_creation_1h_tokens INTEGER,\n             cache_read_tokens        INTEGER,\n             agent_active_ms          INTEGER,\n             usage_unavailable        INTEGER NOT NULL DEFAULT 0,\n             finished                 INTEGER NOT NULL DEFAULT 0,\n             PRIMARY KEY (sample_id, run_id)\n         ) WITHOUT ROWID"]
["table","driver_quota_token_captures","driver_quota_token_captures","CREATE TABLE driver_quota_token_captures (\n             sample_id INTEGER PRIMARY KEY REFERENCES driver_quota_snapshots(id) ON DELETE CASCADE\n         )"]
["table","editorial_actions","editorial_actions","CREATE TABLE editorial_actions (\n             id           INTEGER PRIMARY KEY,\n             product_id   TEXT NOT NULL REFERENCES products(id),\n             execution_id TEXT,\n             pr_url       TEXT,\n             tool_command TEXT NOT NULL,\n             action       TEXT NOT NULL CHECK (action IN ('allow', 'rewrite', 'deny')),\n             reason       TEXT,\n             created_at   TEXT NOT NULL\n         )"]
["table","effort_escalations","effort_escalations","CREATE TABLE effort_escalations (\n             id             TEXT PRIMARY KEY,\n             product_id     TEXT NOT NULL,\n             work_item_id   TEXT NOT NULL,\n             original_level TEXT NOT NULL,\n             new_level      TEXT NOT NULL,\n             markers        TEXT NOT NULL,\n             rule_id        TEXT,\n             created_at     TEXT NOT NULL\n         )"]
["table","engine_availability_intervals","engine_availability_intervals","CREATE TABLE engine_availability_intervals (\n            id TEXT PRIMARY KEY NOT NULL,\n            host_id TEXT NOT NULL,\n            previous_session_id TEXT REFERENCES engine_host_sessions(id) ON DELETE SET NULL,\n            next_session_id TEXT REFERENCES engine_host_sessions(id) ON DELETE SET NULL,\n            kind TEXT NOT NULL CHECK (kind IN ('orderly_unavailable', 'uncertain_exit')),\n            lower_bound_wall_unix_ms INTEGER NOT NULL,\n            upper_bound_wall_unix_ms INTEGER NOT NULL,\n            window_start_wall_unix_ms INTEGER GENERATED ALWAYS AS (\n                CASE\n                    WHEN lower_bound_wall_unix_ms <= upper_bound_wall_unix_ms THEN lower_bound_wall_unix_ms\n                    ELSE upper_bound_wall_unix_ms\n                END\n            ) STORED,\n            window_end_wall_unix_ms INTEGER GENERATED ALWAYS AS (\n                CASE\n                    WHEN lower_bound_wall_unix_ms >= upper_bound_wall_unix_ms THEN lower_bound_wall_unix_ms\n                    ELSE upper_bound_wall_unix_ms\n                END\n            ) STORED,\n            confirmed INTEGER NOT NULL CHECK (confirmed IN (0, 1)),\n            recovery_bracket_id TEXT REFERENCES host_suspension_brackets(id) ON DELETE SET NULL\n        )"]
["table","engine_host_sessions","engine_host_sessions","CREATE TABLE engine_host_sessions (\n            id TEXT PRIMARY KEY NOT NULL,\n            host_id TEXT NOT NULL,\n            session_seq INTEGER NOT NULL DEFAULT 0,\n            boot_id TEXT NOT NULL,\n            machine_id TEXT,\n            clock_pair TEXT NOT NULL,\n            units TEXT NOT NULL DEFAULT 'ns',\n            started_at_wall_unix_ms INTEGER NOT NULL,\n            last_observed_wall_unix_ms INTEGER NOT NULL,\n            last_observed_continuous_ns INTEGER NOT NULL,\n            last_observed_awake_ns INTEGER NOT NULL,\n            last_observed_read_uncertainty_ns INTEGER NOT NULL,\n            shutdown_wall_unix_ms INTEGER,\n            shutdown_continuous_ns INTEGER,\n            shutdown_awake_ns INTEGER,\n            shutdown_read_uncertainty_ns INTEGER,\n            exit_kind TEXT NOT NULL CHECK (exit_kind IN ('live', 'orderly_shutdown', 'uncertain_exit'))\n        )"]
["table","execution_bookmarks","execution_bookmarks","CREATE TABLE execution_bookmarks (\n        execution_id TEXT PRIMARY KEY REFERENCES work_executions(id),\n        repo_path TEXT NOT NULL,\n        host_id TEXT NOT NULL,\n        recovered_from TEXT,\n        recovered_work INTEGER\n    , base_commit TEXT, reconciliation_note TEXT, retired_at TEXT, retired_reason TEXT, archive_cleanup_pending INTEGER NOT NULL DEFAULT 0)"]
["table","execution_declared_waits","execution_declared_waits","CREATE TABLE execution_declared_waits (\n            id TEXT PRIMARY KEY NOT NULL,\n            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n            generation INTEGER NOT NULL CHECK (generation >= 1),\n            proposal_id TEXT,\n            reason TEXT NOT NULL,\n            waiting_on TEXT,\n            declared_at INTEGER NOT NULL,\n            expires_at INTEGER NOT NULL,\n            granted_secs INTEGER NOT NULL CHECK (granted_secs > 0),\n            declared_after_seq INTEGER,\n            state TEXT NOT NULL CHECK (state IN ('active', 'renewed', 'cancelled', 'expired')),\n            superseded_by_generation INTEGER,\n            ended_at INTEGER,\n            observed_expired_at INTEGER,\n            end_reason TEXT,\n            UNIQUE (execution_id, generation)\n        )"]
["table","execution_driver_decisions","execution_driver_decisions","CREATE TABLE execution_driver_decisions (\n             execution_id      TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,\n             work_item_id      TEXT NOT NULL,\n             driver            TEXT,\n             reason            TEXT NOT NULL,\n             split_at_decision TEXT,\n             created_at        TEXT NOT NULL\n         , model TEXT)"]
["table","execution_excluded_workspaces","execution_excluded_workspaces","CREATE TABLE execution_excluded_workspaces (\n                        execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n                        workspace_id TEXT NOT NULL,\n                        created_at TEXT NOT NULL,\n                        PRIMARY KEY (execution_id, workspace_id)\n                    )"]
["table","execution_guardrail_events","execution_guardrail_events","CREATE TABLE execution_guardrail_events (\n            id TEXT PRIMARY KEY NOT NULL,\n            event_key TEXT NOT NULL UNIQUE,\n            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n            event_kind TEXT NOT NULL CHECK (event_kind IN ('stale_reap', 'stale_reap_cleanup_failed', 'wait_expired')),\n            occurred_at INTEGER NOT NULL,\n            observed_at INTEGER NOT NULL,\n            wait_id TEXT REFERENCES execution_declared_waits(id) ON DELETE SET NULL,\n            wait_generation INTEGER,\n            reap_path TEXT,\n            cleanup_stage TEXT,\n            detail TEXT,\n            details_json TEXT\n        )"]
["table","execution_restore_reports","execution_restore_reports","CREATE TABLE execution_restore_reports (execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE, report TEXT NOT NULL)"]
["table","execution_sol_decisions","execution_sol_decisions","CREATE TABLE execution_sol_decisions (\n            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,\n            eligible INTEGER NOT NULL, bucket INTEGER NOT NULL,\n            percentage INTEGER NOT NULL, escalated INTEGER NOT NULL,\n            arm TEXT NOT NULL, selected_model TEXT NOT NULL\n         )"]
["table","execution_state_transitions","execution_state_transitions","CREATE TABLE execution_state_transitions (\n            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,\n            changed_at INTEGER NOT NULL,\n            age_is_lower_bound INTEGER NOT NULL DEFAULT 0\n         )"]
["table","execution_wait_history","execution_wait_history","CREATE TABLE execution_wait_history (\n            id INTEGER PRIMARY KEY AUTOINCREMENT,\n            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n            changed_at INTEGER NOT NULL,\n            age_is_lower_bound INTEGER NOT NULL DEFAULT 0\n         )"]
["table","execution_wait_resumes","execution_wait_resumes","CREATE TABLE execution_wait_resumes (\n            wait_id TEXT PRIMARY KEY REFERENCES execution_declared_waits(id) ON DELETE CASCADE,\n            probe_id TEXT,\n            state TEXT NOT NULL CHECK (state IN ('queued', 'writing', 'written', 'resumed', 'failed')),\n            observed_at INTEGER NOT NULL,\n            detail TEXT NOT NULL\n        )"]
["table","finding_decision_explanations","finding_decision_explanations","CREATE TABLE finding_decision_explanations (\n            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,\n            finished INTEGER NOT NULL DEFAULT 0,\n            enqueued_at INTEGER NOT NULL\n        )"]
["table","fleet_episode_actions","fleet_episode_actions","CREATE TABLE fleet_episode_actions (\n            id TEXT PRIMARY KEY,\n            gatekeeper_event_id TEXT NOT NULL REFERENCES fleet_episodes(id),\n            action_kind TEXT NOT NULL,\n            target_id TEXT NOT NULL,\n            detail_json TEXT NOT NULL,\n            created_at TEXT NOT NULL\n        )"]
["table","fleet_episodes","fleet_episodes","CREATE TABLE fleet_episodes (\n            id TEXT PRIMARY KEY,\n            condition_kind TEXT NOT NULL,\n            scope_json TEXT NOT NULL,\n            condition_json TEXT NOT NULL,\n            opened_at INTEGER NOT NULL,\n            closed_at INTEGER,\n            review_state TEXT NOT NULL DEFAULT 'suppressed'\n                CHECK (review_state IN ('suppressed', 'queued', 'evaluating', 'reviewed')),\n            coordinator_spawn_token TEXT,\n            review_started_at INTEGER,\n            evaluation_attempts INTEGER NOT NULL DEFAULT 0,\n            reviewed_at INTEGER,\n            review_decision TEXT CHECK (review_decision IN ('acted', 'waited', 'escalated')),\n            decision_summary TEXT\n        )"]
["table","followup_materializations","followup_materializations","CREATE TABLE followup_materializations (\n            attention_id TEXT PRIMARY KEY NOT NULL REFERENCES attentions(id),\n            task_id TEXT NOT NULL REFERENCES tasks(id),\n            question_id TEXT UNIQUE REFERENCES operator_questions(id)\n         )"]
["table","gatekeeper_actions","gatekeeper_actions","CREATE TABLE gatekeeper_actions (\n    id                  TEXT PRIMARY KEY,\n    gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),\n    action_kind         TEXT NOT NULL,\n    target_id           TEXT NOT NULL,\n    detail_json         TEXT NOT NULL,\n    created_at          TEXT NOT NULL\n)"]
["table","gatekeeper_event_operator_edits","gatekeeper_event_operator_edits","CREATE TABLE gatekeeper_event_operator_edits (\n            gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),\n            work_item_id TEXT NOT NULL,\n            PRIMARY KEY (gatekeeper_event_id, work_item_id)\n        )"]
["table","gatekeeper_events","gatekeeper_events","CREATE TABLE gatekeeper_events (\n    id                       TEXT PRIMARY KEY,\n    work_item_id             TEXT NOT NULL,\n    product_id               TEXT NOT NULL,\n    execution_id             TEXT NOT NULL,\n    proposal_id              TEXT,\n    operator_question_id     TEXT,\n    trigger_kind             TEXT NOT NULL,\n    original_payload_json    TEXT NOT NULL,\n    task_snapshot_updated_at TEXT NOT NULL,\n    task_description_sha256  TEXT NOT NULL,\n    state                    TEXT NOT NULL CHECK (state IN ('queued', 'evaluating', 'resolved', 'passthrough')),\n    disposition              TEXT,\n    decision_summary         TEXT,\n    result_question_id       TEXT,\n    coordinator_spawn_token  TEXT,\n    created_at               TEXT NOT NULL,\n    started_at               TEXT,\n    resolved_at              TEXT\n, evaluation_attempts INTEGER NOT NULL DEFAULT 0)"]
["table","gatekeeper_mutation_context","gatekeeper_mutation_context","CREATE TABLE gatekeeper_mutation_context (\n            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),\n            event_id TEXT NOT NULL REFERENCES gatekeeper_events(id)\n        )"]
["table","github_api_calls","github_api_calls","CREATE TABLE github_api_calls (\n             id               INTEGER PRIMARY KEY,\n             -- Epoch MILLISECONDS (integer), not a string. See the doc\n             -- comment on migrate_github_api_calls_table.\n             started_at_ms    INTEGER NOT NULL,\n             -- Subsystem that made the call ('merge_poller.sweep',\n             -- 'ci_watch', …), or 'unattributed' when no scope was active.\n             caller           TEXT NOT NULL,\n             -- 'graphql' | 'rest' | 'cli'. GraphQL and REST are metered\n             -- against separate hourly buckets and must not be summed.\n             api              TEXT NOT NULL,\n             verb             TEXT NOT NULL,\n             endpoint         TEXT NOT NULL,\n             -- 'ok' | 'error' | 'rate_limited'.\n             outcome          TEXT NOT NULL,\n             duration_ms      INTEGER NOT NULL,\n             -- GraphQL points this call cost (REST: 1 request). NULL when\n             -- the response carried no reading.\n             points_cost      INTEGER,\n             points_remaining INTEGER,\n             points_limit     INTEGER,\n             -- Epoch MILLISECONDS (integer) of the quota-window reset.\n             reset_at_ms      INTEGER\n         )"]
["table","github_merge_intents","github_merge_intents","CREATE TABLE github_merge_intents (\n             id           TEXT PRIMARY KEY,\n             work_item_id TEXT NOT NULL,\n             pr_url       TEXT NOT NULL,\n             head_sha     TEXT NOT NULL,\n             status       TEXT NOT NULL,\n             created_at   TEXT NOT NULL\n         )"]
["table","guide_comment_outcomes","guide_comment_outcomes","CREATE TABLE guide_comment_outcomes (\n             comment_id TEXT PRIMARY KEY,\n             revise_task_id TEXT NOT NULL,\n             disposition TEXT NOT NULL,\n             response TEXT NOT NULL,\n             request_regeneration INTEGER NOT NULL DEFAULT 0,\n             created_at TEXT NOT NULL\n         )"]
["table","host_capabilities","host_capabilities","CREATE TABLE host_capabilities (\n             host_id    TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,\n             capability TEXT NOT NULL,\n             source     TEXT NOT NULL,\n             PRIMARY KEY (host_id, capability)\n         )"]
["table","host_clock_samples","host_clock_samples","CREATE TABLE host_clock_samples (\n            id TEXT PRIMARY KEY NOT NULL,\n            session_id TEXT NOT NULL REFERENCES engine_host_sessions(id) ON DELETE CASCADE,\n            host_id TEXT NOT NULL,\n            boot_id TEXT NOT NULL,\n            machine_id TEXT,\n            clock_pair TEXT NOT NULL,\n            units TEXT NOT NULL DEFAULT 'ns',\n            wall_unix_ms INTEGER NOT NULL,\n            continuous_ns INTEGER NOT NULL,\n            awake_ns INTEGER NOT NULL,\n            read_uncertainty_ns INTEGER NOT NULL,\n            trigger TEXT NOT NULL CHECK (trigger IN (\n                'startup', 'periodic', 'shutdown', 'execution_start', 'execution_end',\n                'recovery', 'execution_recovery', 'execution_uncertain'\n            )),\n            execution_id TEXT\n        )"]
["table","host_command_journals","host_command_journals","CREATE TABLE host_command_journals (\n            host_id    TEXT PRIMARY KEY,\n            journal_id TEXT NOT NULL,\n            received   INTEGER NOT NULL DEFAULT 0\n         )"]
["table","host_commands","host_commands","CREATE TABLE host_commands (\n            host_id          TEXT NOT NULL,\n            command_id       TEXT NOT NULL,\n            sequence         INTEGER,\n            run_execution_id TEXT,\n            run_generation   INTEGER,\n            run_id           TEXT,\n            spawn_token      TEXT,\n            request          BLOB NOT NULL,\n            wire             BLOB NOT NULL,\n            result           BLOB,\n            created_at_ms    INTEGER NOT NULL,\n            settled_at_ms    INTEGER,\n            PRIMARY KEY (host_id, command_id)\n         )"]
["table","host_load_samples","host_load_samples","CREATE TABLE host_load_samples (\n             -- Epoch MILLISECONDS (integer), UTC.\n             ts_ms                  INTEGER PRIMARY KEY,\n             logical_cpus           INTEGER,\n             load_avg_1m            REAL,\n             load_avg_5m            REAL,\n             load_avg_15m           REAL,\n             cpu_busy_pct           REAL,\n             cpu_user_pct           REAL,\n             cpu_system_pct         REAL,\n             cpu_idle_pct           REAL,\n             mem_total_bytes        INTEGER,\n             mem_used_bytes         INTEGER,\n             mem_compressor_bytes   INTEGER,\n             mem_free_bytes         INTEGER,\n             mem_available_bytes    INTEGER,\n             mem_pressure_level_pct INTEGER,\n             swap_total_bytes       INTEGER,\n             swap_used_bytes        INTEGER\n         )"]
["table","host_suspension_brackets","host_suspension_brackets","CREATE TABLE host_suspension_brackets (\n            id TEXT PRIMARY KEY NOT NULL,\n            session_id TEXT NOT NULL REFERENCES engine_host_sessions(id) ON DELETE CASCADE,\n            host_id TEXT NOT NULL,\n            start_sample_id TEXT REFERENCES host_clock_samples(id) ON DELETE SET NULL,\n            end_sample_id TEXT REFERENCES host_clock_samples(id) ON DELETE SET NULL,\n            start_wall_unix_ms INTEGER NOT NULL,\n            end_wall_unix_ms INTEGER NOT NULL,\n            window_start_wall_unix_ms INTEGER GENERATED ALWAYS AS (\n                CASE\n                    WHEN start_wall_unix_ms <= end_wall_unix_ms THEN start_wall_unix_ms\n                    ELSE end_wall_unix_ms\n                END\n            ) STORED,\n            window_end_wall_unix_ms INTEGER GENERATED ALWAYS AS (\n                CASE\n                    WHEN start_wall_unix_ms >= end_wall_unix_ms THEN start_wall_unix_ms\n                    ELSE end_wall_unix_ms\n                END\n            ) STORED,\n            outcome TEXT NOT NULL CHECK (outcome IN ('measured', 'discontinuity')),\n            clock_pair TEXT,\n            units TEXT NOT NULL DEFAULT 'ns',\n            continuous_delta_ns INTEGER,\n            awake_delta_ns INTEGER,\n            suspended_ns INTEGER,\n            suspended_min_ns INTEGER,\n            suspended_max_ns INTEGER,\n            read_uncertainty_ns INTEGER,\n            epoch_discontinuity INTEGER NOT NULL DEFAULT 0 CHECK (epoch_discontinuity IN (0, 1)),\n            epoch_wall_delta_ms INTEGER,\n            epoch_continuous_delta_ms INTEGER,\n            epoch_skew_ms INTEGER,\n            discontinuity_kind TEXT\n        )"]
["table","host_transports","host_transports","CREATE TABLE host_transports (\n            host_id       TEXT PRIMARY KEY,\n            transport     TEXT NOT NULL,\n            updated_at_ms INTEGER NOT NULL\n         )"]
["table","hosts","hosts","CREATE TABLE hosts (\n             id             TEXT PRIMARY KEY,\n             ssh_target     TEXT,\n             pool_size      INTEGER NOT NULL DEFAULT 1,\n             enabled        INTEGER NOT NULL DEFAULT 1,\n             last_seen_at   TEXT,\n             last_error_text TEXT,\n             created_at     TEXT NOT NULL\n         , consecutive_failures INTEGER NOT NULL DEFAULT 0)"]
["table","idea_short_id_sequences","idea_short_id_sequences","CREATE TABLE idea_short_id_sequences (\n             product_id TEXT PRIMARY KEY,\n             next_value INTEGER NOT NULL\n         )"]
["table","ideas","ideas","CREATE TABLE ideas (\n             id                TEXT PRIMARY KEY,\n             short_id          INTEGER,\n             product_id        TEXT NOT NULL,\n             name              TEXT NOT NULL,\n             body              TEXT NOT NULL DEFAULT '',\n             status            TEXT NOT NULL DEFAULT 'draft',\n             graduated_to_id   TEXT,\n             created_via       TEXT NOT NULL DEFAULT 'unknown',\n             created_at        TEXT NOT NULL,\n             updated_at        TEXT NOT NULL\n         )"]
["table","legacy_destinations","legacy_destinations","CREATE TABLE legacy_destinations (\n            execution_id  TEXT PRIMARY KEY,\n            host_id       TEXT NOT NULL,\n            transport     TEXT NOT NULL,\n            claimed_at_ms INTEGER NOT NULL\n         )"]
["table","legacy_store_cleanups","legacy_store_cleanups","CREATE TABLE legacy_store_cleanups (\n            host_id TEXT NOT NULL,\n            repo_path TEXT NOT NULL,\n            cube_repo_id TEXT,\n            attempts INTEGER NOT NULL DEFAULT 0,\n            last_attempt_at TEXT,\n            last_error TEXT,\n            completed_at TEXT,\n            archived_count INTEGER NOT NULL DEFAULT 0,\n            forgotten_count INTEGER NOT NULL DEFAULT 0,\n            kept_count INTEGER NOT NULL DEFAULT 0,\n            gc_error TEXT,\n            PRIMARY KEY (host_id, repo_path)\n         )"]
["table","magic_wand_dispatches","magic_wand_dispatches","CREATE TABLE magic_wand_dispatches (\n             id            TEXT PRIMARY KEY,\n             comment_id    TEXT NOT NULL REFERENCES work_comments(id),\n             artifact_kind TEXT NOT NULL,\n             artifact_id   TEXT NOT NULL,\n             doc_version   TEXT NOT NULL,\n             status        TEXT NOT NULL,\n             input_tokens  INTEGER,\n             output_tokens INTEGER,\n             result_md     TEXT,\n             error_kind    TEXT,\n             anchor_warning INTEGER NOT NULL DEFAULT 0,\n             created_at    TEXT NOT NULL,\n             resolved_at   TEXT\n         , chore_id TEXT)"]
["table","merge_confirmed_revisions","merge_confirmed_revisions","CREATE TABLE merge_confirmed_revisions (\n            request_id   TEXT PRIMARY KEY,\n            work_item_id TEXT NOT NULL,\n            pr_url       TEXT NOT NULL,\n            revision_ids TEXT NOT NULL,\n            intent_id    TEXT,\n            created_at   TEXT NOT NULL\n         )"]
["table","merge_conflict_owed_fixes","merge_conflict_owed_fixes","CREATE TABLE merge_conflict_owed_fixes (\n             merge_intent_id TEXT    PRIMARY KEY NOT NULL REFERENCES merge_intents(id) ON DELETE CASCADE,\n             source          TEXT    NOT NULL,\n             head_sha        TEXT,\n             observed_at     INTEGER NOT NULL,\n             declined_reason TEXT\n         )"]
["table","merge_github_retries","merge_github_retries","CREATE TABLE merge_github_retries (\n        intent_id TEXT PRIMARY KEY REFERENCES merge_intents(id) ON DELETE CASCADE,\n        failures INTEGER NOT NULL, next_retry_at INTEGER NOT NULL\n    )"]
["table","merge_intent_audit_cursor","merge_intent_audit_cursor","CREATE TABLE merge_intent_audit_cursor (\n            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),\n            audit_id INTEGER NOT NULL\n         )"]
["table","merge_intent_review_attempts","merge_intent_review_attempts","CREATE TABLE merge_intent_review_attempts (\n        intent_id TEXT NOT NULL, head_sha TEXT NOT NULL, attempts INTEGER NOT NULL,\n        last_attempt INTEGER NOT NULL, error_class TEXT, detail TEXT,\n        PRIMARY KEY(intent_id, head_sha))"]
["table","merge_intents","merge_intents","CREATE TABLE merge_intents (\n            id                TEXT PRIMARY KEY,\n            work_item_id      TEXT NOT NULL,\n            pr_url            TEXT NOT NULL,\n            status            TEXT NOT NULL,\n            approved_head_sha TEXT,\n            decided_head_sha  TEXT,\n            reason            TEXT,\n            detail            TEXT,\n            automatic_merges  INTEGER NOT NULL DEFAULT 0,\n            fix_owed_since    TEXT,\n            on_card           INTEGER NOT NULL DEFAULT 1,\n            created_at        TEXT NOT NULL,\n            ended_at          TEXT\n         , last_dequeue_at INTEGER, traced_at TEXT, last_dequeue_reason TEXT, origin TEXT NOT NULL DEFAULT 'unknown'\n                CHECK (origin IN ('human', 'automatic', 'unknown')), decision_id TEXT\n                REFERENCES auto_merge_decisions(id), head_bounce TEXT)"]
["table","merge_request_endings","merge_request_endings","CREATE TABLE merge_request_endings (\n            intent_id TEXT PRIMARY KEY REFERENCES merge_intents(id),\n            explanation TEXT NOT NULL,\n            comparison_attempted_at INTEGER\n         )"]
["table","metadata","metadata","CREATE TABLE metadata (\n                key TEXT PRIMARY KEY,\n                value TEXT NOT NULL\n            )"]
["table","metrics_counter","metrics_counter","CREATE TABLE metrics_counter (\n             name           TEXT PRIMARY KEY,\n             value          INTEGER NOT NULL,\n             updated_at_ms  INTEGER NOT NULL,\n             description    TEXT NOT NULL\n         )"]
["table","metrics_gauge","metrics_gauge","CREATE TABLE metrics_gauge (\n             name             TEXT PRIMARY KEY,\n             value            INTEGER NOT NULL,\n             observed_at_ms   INTEGER NOT NULL,\n             description      TEXT NOT NULL\n         )"]
["table","network_probe_results","network_probe_results","CREATE TABLE network_probe_results (\n            host_id TEXT NOT NULL,\n            endpoint TEXT NOT NULL,\n            probed_at INTEGER NOT NULL,\n            reachable INTEGER NOT NULL,\n            consecutive_failures INTEGER NOT NULL DEFAULT 0,\n            evidence_json TEXT NOT NULL,\n            PRIMARY KEY (host_id, endpoint)\n         )"]
["table","operator_question_links","operator_question_links","CREATE TABLE operator_question_links (\n            id TEXT PRIMARY KEY,\n            canonical_question_id TEXT NOT NULL REFERENCES operator_questions(id),\n            work_item_id TEXT NOT NULL REFERENCES tasks(id),\n            execution_id TEXT NOT NULL,\n            proposal_id TEXT NOT NULL,\n            question_json TEXT,\n            status TEXT NOT NULL CHECK (status IN ('open', 'answered', 'withdrawn')),\n            created_at TEXT NOT NULL,\n            resolved_at TEXT,\n            withdrawn_reason TEXT\n        )"]
["table","operator_questions","operator_questions","CREATE TABLE \"operator_questions\" (\n            id TEXT PRIMARY KEY,\n            work_item_id TEXT NOT NULL,\n            execution_id TEXT,\n            proposal_id TEXT,\n            question_json TEXT NOT NULL,\n            status TEXT NOT NULL CHECK (status IN ('pending_gatekeeper', 'open', 'answered', 'withdrawn')),\n            answer_json TEXT,\n            answered_by TEXT,\n            answered_at TEXT,\n            withdrawn_reason TEXT,\n            created_at TEXT NOT NULL,\n            stuck_classification TEXT NOT NULL DEFAULT 'unknown_legacy',\n            conflict_resolution_id TEXT,\n            dismissal_json TEXT,\n            supersede_close_json TEXT,\n            original_question_json TEXT,\n            gatekeeper_event_id TEXT REFERENCES gatekeeper_events(id),\n            complete_item_on_yes INTEGER NOT NULL DEFAULT 0\n        , question_kind TEXT NOT NULL DEFAULT 'worker', withdrawn_at TEXT, ci_rerun_json TEXT)"]
["table","origin_gaps","origin_gaps","CREATE TABLE origin_gaps (\n            id TEXT PRIMARY KEY,\n            source_key TEXT NOT NULL UNIQUE,\n            product_id TEXT NOT NULL,\n            origin_task_id TEXT NOT NULL,\n            chain_root_id TEXT NOT NULL,\n            blocker_kind TEXT NOT NULL CHECK (\n                blocker_kind IN ('access', 'credentials', 'hardware_environment', 'owner_decision', 'other')\n            ),\n            summary TEXT NOT NULL,\n            reason TEXT NOT NULL,\n            unblock_condition TEXT NOT NULL,\n            execution_id TEXT,\n            proposal_id TEXT,\n            review_finding_id TEXT,\n            state TEXT NOT NULL CHECK (state IN ('pending', 'open', 'answered', 'dismissed', 'closed')),\n            question_id TEXT,\n            question_json TEXT,\n            decision TEXT,\n            decision_json TEXT,\n            decision_note TEXT,\n            decided_by TEXT,\n            decided_at TEXT,\n            closure_reason TEXT,\n            created_at TEXT NOT NULL,\n            updated_at TEXT NOT NULL\n         )"]
["table","pane_summaries","pane_summaries","CREATE TABLE pane_summaries (\n                work_item_id TEXT PRIMARY KEY,\n                summary TEXT NOT NULL,\n                basis_hash TEXT NOT NULL,\n                created_at TEXT NOT NULL\n            )"]
["table","parking_audit_context","parking_audit_context","CREATE TABLE parking_audit_context (\n    singleton INTEGER PRIMARY KEY CHECK(singleton = 1) DEFAULT 1,\n    basis TEXT NOT NULL,\n    actor TEXT NOT NULL\n)"]
["table","parking_audit_sink","parking_audit_sink","CREATE TABLE parking_audit_sink (\n    work_item_id TEXT NOT NULL,\n    old_value TEXT,\n    new_value TEXT,\n    actor TEXT NOT NULL,\n    changed_at TEXT NOT NULL,\n    basis TEXT NOT NULL\n)"]
["table","parking_cancelled_executions","parking_cancelled_executions","CREATE TABLE parking_cancelled_executions (\n            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE\n        )"]
["table","planner_runs","planner_runs","CREATE TABLE planner_runs (\n             id             TEXT PRIMARY KEY,\n             project_id     TEXT NOT NULL,\n             product_id     TEXT NOT NULL,\n             design_task_id TEXT,\n             caller         TEXT NOT NULL,\n             doc_ref        TEXT,\n             model          TEXT,\n             input_summary  TEXT,\n             raw_output     TEXT,\n             effort_audit   TEXT,\n             notes          TEXT,\n             outcome        TEXT NOT NULL,\n             result_summary TEXT,\n             created_at     TEXT NOT NULL,\n             updated_at     TEXT NOT NULL\n         )"]
["table","post_start_islands","post_start_islands","CREATE TABLE post_start_islands (\n             id INTEGER PRIMARY KEY AUTOINCREMENT,\n             driver TEXT NOT NULL, worker_kind TEXT NOT NULL,\n             failures INTEGER NOT NULL DEFAULT 0, recent_items INTEGER NOT NULL DEFAULT 0,\n             distinct_items INTEGER NOT NULL DEFAULT 0\n         )"]
["table","post_start_items","post_start_items","CREATE TABLE post_start_items (\n             island INTEGER NOT NULL REFERENCES post_start_islands(id),\n             work_item_id TEXT NOT NULL, failures INTEGER NOT NULL,\n             PRIMARY KEY(island, work_item_id)\n         )"]
["table","post_start_members","post_start_members","CREATE TABLE post_start_members (\n             execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,\n             sequence INTEGER NOT NULL UNIQUE,\n             island INTEGER NOT NULL REFERENCES post_start_islands(id),\n             work_item_id TEXT NOT NULL, finish_epoch INTEGER NOT NULL\n         )"]
["table","post_start_pairs","post_start_pairs","CREATE TABLE post_start_pairs (\n             driver TEXT NOT NULL, worker_kind TEXT NOT NULL,\n             island INTEGER NOT NULL REFERENCES post_start_islands(id),\n             PRIMARY KEY(driver, worker_kind)\n         )"]
["table","post_start_resets","post_start_resets","CREATE TABLE post_start_resets (\n             sequence INTEGER NOT NULL, driver TEXT NOT NULL, worker_kind TEXT NOT NULL,\n             PRIMARY KEY(sequence, driver, worker_kind)\n         )"]
["table","post_start_terminals","post_start_terminals","CREATE TABLE post_start_terminals (\n             sequence INTEGER PRIMARY KEY AUTOINCREMENT,\n             execution_id TEXT NOT NULL UNIQUE REFERENCES work_executions(id) ON DELETE CASCADE,\n             island INTEGER REFERENCES post_start_islands(id)\n         )"]
["table","pr_family_outcomes","pr_family_outcomes","CREATE TABLE pr_family_outcomes (\n            work_item_id  TEXT PRIMARY KEY,\n            opened_at     TEXT NOT NULL,\n            first_driver  TEXT,\n            baseline_head TEXT,\n            first_head    TEXT,\n            first_ci      TEXT,\n            merged_at     TEXT\n         , first_green_at TEXT, green_tracked INTEGER NOT NULL DEFAULT 0)"]
["table","pr_merge_evidence","pr_merge_evidence","CREATE TABLE pr_merge_evidence (\n            root_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,\n            canonical_pr_url TEXT NOT NULL,\n            observed_at TEXT NOT NULL,\n            PRIMARY KEY (root_task_id, canonical_pr_url)\n         )"]
["table","pr_review_batch_members","pr_review_batch_members","CREATE TABLE \"pr_review_batch_members\" (\n             id                 TEXT PRIMARY KEY,\n             batch_id           TEXT NOT NULL REFERENCES pr_review_batches(id) ON DELETE CASCADE,\n             attempt            INTEGER NOT NULL CHECK (attempt >= 1),\n             created_at         TEXT NOT NULL,\n             provider_effort    TEXT NOT NULL,\n             requested_driver   TEXT NOT NULL,\n             resolved_model     TEXT NOT NULL,\n             role               TEXT NOT NULL CHECK (role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')),\n             status             TEXT NOT NULL CHECK (status IN ('pending', 'running', 'reported', 'failed')),\n             updated_at         TEXT NOT NULL,\n             execution_id       TEXT REFERENCES work_executions(id) ON DELETE SET NULL,\n             report_proposal_id TEXT,\n             terminal_at        TEXT,\n             UNIQUE (batch_id, role, attempt),\n             UNIQUE (execution_id)\n         )"]
["table","pr_review_batches","pr_review_batches","CREATE TABLE \"pr_review_batches\" (\n                 id TEXT PRIMARY KEY,\n                 cycle_root_id TEXT NOT NULL,\n                 base_sha TEXT NOT NULL,\n                 classification_json TEXT NOT NULL,\n                 created_at TEXT NOT NULL,\n                 phase TEXT NOT NULL CHECK (phase IN ('pre_merge', 'post_merge')),\n                 pr_number INTEGER NOT NULL,\n                 pr_url TEXT NOT NULL,\n                 status TEXT NOT NULL CHECK (status IN ('collecting', 'supervising', 'applying', 'completed', 'failed')),\n                 target_sha TEXT NOT NULL,\n                 updated_at TEXT NOT NULL,\n                 completed_at TEXT,\n                 final_verdict_proposal_id TEXT,\n                 merge_sha TEXT,\n                 generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1), explicit INTEGER NOT NULL DEFAULT 0, producing_work_item_id TEXT, single_reviewer INTEGER NOT NULL DEFAULT 0, delta_rereview_arm TEXT, quota_parked_reason TEXT, quota_parked_until INTEGER,\n                 CHECK (phase = 'pre_merge' OR generation = 1),\n                 UNIQUE (cycle_root_id, phase, target_sha, generation)\n             )"]
["table","pr_review_finding_dispositions","pr_review_finding_dispositions","CREATE TABLE pr_review_finding_dispositions (\n             id                     TEXT PRIMARY KEY,\n             proposal_id            TEXT NOT NULL,\n             work_item_id           TEXT NOT NULL,\n             pr_url                 TEXT,\n             review_round           INTEGER NOT NULL DEFAULT 0,\n             finding_id             TEXT NOT NULL,\n             severity               TEXT NOT NULL,\n             reviewer_sources_json  TEXT NOT NULL DEFAULT '[]',\n             disposition            TEXT NOT NULL,\n             evidence               TEXT NOT NULL,\n             triggered_confirmation INTEGER NOT NULL DEFAULT 0,\n             owner_answer           TEXT,\n             owner_answered_at      TEXT,\n             created_at             TEXT NOT NULL,\n             updated_at             TEXT NOT NULL\n         , confirmation_question_id TEXT, finding_snapshot TEXT)"]
["table","pr_review_guide_attempts","pr_review_guide_attempts","CREATE TABLE pr_review_guide_attempts (\n            id TEXT PRIMARY KEY,\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),\n            comparison_id TEXT NOT NULL REFERENCES pr_review_guide_source_comparisons(id),\n            request_epoch INTEGER NOT NULL,\n            ordinal INTEGER NOT NULL,\n            execution_id TEXT,\n            status TEXT NOT NULL,\n            prompt_version TEXT NOT NULL,\n            driver TEXT,\n            model TEXT,\n            effort_value TEXT,\n            error TEXT,\n            retries INTEGER NOT NULL DEFAULT 0,\n            idempotency_token TEXT,\n            created_at TEXT NOT NULL,\n            started_at TEXT,\n            finished_at TEXT\n        , provider_usage_json TEXT, failed_pre_start INTEGER NOT NULL DEFAULT 0, failed_by_build TEXT)"]
["table","pr_review_guide_automatic_attempts","pr_review_guide_automatic_attempts","CREATE TABLE pr_review_guide_automatic_attempts (\n            attempt_id TEXT PRIMARY KEY REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE\n         )"]
["table","pr_review_guide_head_ancestry","pr_review_guide_head_ancestry","CREATE TABLE pr_review_guide_head_ancestry (\n            root_task_id TEXT NOT NULL,\n            pr_url TEXT NOT NULL,\n            parent_sha TEXT NOT NULL,\n            child_sha TEXT NOT NULL,\n            PRIMARY KEY(root_task_id, pr_url, parent_sha, child_sha)\n         )"]
["table","pr_review_guide_request_tokens","pr_review_guide_request_tokens","CREATE TABLE pr_review_guide_request_tokens (\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id) ON DELETE CASCADE,\n            token TEXT NOT NULL,\n            attempt_id TEXT NOT NULL REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE,\n            PRIMARY KEY (series_id, token)\n        )"]
["table","pr_review_guide_revision_heads","pr_review_guide_revision_heads","CREATE TABLE pr_review_guide_revision_heads (\n            root_task_id TEXT NOT NULL,\n            pr_url TEXT NOT NULL,\n            head_sha TEXT NOT NULL,\n            revision_task_id TEXT NOT NULL,\n            observation_sequence INTEGER NOT NULL,\n            PRIMARY KEY(root_task_id, pr_url, head_sha)\n         )"]
["table","pr_review_guide_source_comparisons","pr_review_guide_source_comparisons","CREATE TABLE pr_review_guide_source_comparisons (\n            id TEXT PRIMARY KEY,\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),\n            observation_sequence INTEGER NOT NULL,\n            observed_base_sha TEXT NOT NULL,\n            merge_base_sha TEXT NOT NULL,\n            head_sha TEXT NOT NULL,\n            trigger TEXT NOT NULL,\n            packet_hash TEXT NOT NULL,\n            complete INTEGER NOT NULL CHECK (complete IN (0, 1)),\n            omission_count INTEGER NOT NULL DEFAULT 0,\n            packet_path TEXT,\n            omission_summary_json TEXT,\n            captured_at TEXT NOT NULL, probe_base_sha TEXT, attempt_count INTEGER NOT NULL DEFAULT 1, doc_only INTEGER,\n            UNIQUE(series_id, observed_base_sha, head_sha)\n        )"]
["table","pr_review_guide_source_observation_sequence","pr_review_guide_source_observation_sequence","CREATE TABLE pr_review_guide_source_observation_sequence (\n            id INTEGER PRIMARY KEY CHECK (id = 1),\n            last_sequence INTEGER NOT NULL\n        )"]
["table","pr_review_guide_source_series","pr_review_guide_source_series","CREATE TABLE pr_review_guide_source_series (\n            id TEXT PRIMARY KEY,\n            root_task_id TEXT NOT NULL,\n            canonical_pr_url TEXT NOT NULL UNIQUE,\n            latest_observation_sequence INTEGER NOT NULL DEFAULT 0,\n            selected_comparison_id TEXT,\n            last_capture_error TEXT,\n            created_at TEXT NOT NULL,\n            updated_at TEXT NOT NULL\n        , guide_lifecycle TEXT NOT NULL DEFAULT 'idle', request_epoch INTEGER NOT NULL DEFAULT 0, readable_version_id TEXT)"]
["table","pr_review_guide_terminal_observations","pr_review_guide_terminal_observations","CREATE TABLE pr_review_guide_terminal_observations (\n            root_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,\n            canonical_pr_url TEXT NOT NULL,\n            observed_at TEXT NOT NULL, disposition TEXT,\n            PRIMARY KEY (root_task_id, canonical_pr_url)\n         )"]
["table","pr_review_guide_updates","pr_review_guide_updates","CREATE TABLE pr_review_guide_updates (\n            attempt_id TEXT PRIMARY KEY REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE,\n            previous_version_id TEXT NOT NULL REFERENCES pr_review_guide_versions(id) ON DELETE CASCADE\n         )"]
["table","pr_review_guide_versions","pr_review_guide_versions","CREATE TABLE pr_review_guide_versions (\n            id TEXT PRIMARY KEY,\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),\n            comparison_id TEXT NOT NULL REFERENCES pr_review_guide_source_comparisons(id),\n            attempt_id TEXT NOT NULL REFERENCES pr_review_guide_attempts(id),\n            markdown TEXT NOT NULL,\n            raw_output TEXT NOT NULL,\n            content_hash TEXT NOT NULL,\n            prompt_version TEXT NOT NULL,\n            generated_at TEXT NOT NULL\n        )"]
["table","pr_review_scope_decisions","pr_review_scope_decisions","CREATE TABLE pr_review_scope_decisions (\n    id TEXT PRIMARY KEY,\n    product_id TEXT NOT NULL,\n    work_item_id TEXT NOT NULL,\n    decision_task_id TEXT NOT NULL,\n    proposal_id TEXT NOT NULL,\n    pr_number INTEGER NOT NULL,\n    review_round INTEGER NOT NULL,\n    finding_id TEXT NOT NULL,\n    finding_file TEXT NOT NULL,\n    finding_title TEXT NOT NULL,\n    finding_key TEXT NOT NULL,\n    severity TEXT NOT NULL,\n    scope_reason TEXT NOT NULL,\n    trigger_a INTEGER NOT NULL DEFAULT 0,\n    trigger_b INTEGER NOT NULL DEFAULT 0,\n    trigger_c INTEGER NOT NULL DEFAULT 0,\n    trigger_d INTEGER NOT NULL DEFAULT 0,\n    answer TEXT NOT NULL DEFAULT 'unanswered',\n    raised_at INTEGER NOT NULL,\n    answered_at INTEGER, pr_url TEXT, pr_title TEXT,\n    UNIQUE(proposal_id, finding_id)\n)"]
["table","pr_review_verdicts","pr_review_verdicts","CREATE TABLE pr_review_verdicts (\n             id                  TEXT PRIMARY KEY,\n             execution_id        TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n             work_item_id        TEXT NOT NULL,\n             head_sha            TEXT,\n             findings_count      INTEGER NOT NULL DEFAULT 0,\n             revision_warranted  INTEGER NOT NULL DEFAULT 0,\n             gate_outcome        TEXT NOT NULL,\n             revision_task_id    TEXT,\n             created_at          TEXT NOT NULL\n         , batch_id TEXT, proposal_id TEXT, held_back_finding_ids_json TEXT NOT NULL DEFAULT '[]')"]
["table","product_decisions","product_decisions","CREATE TABLE product_decisions (\n             id                    TEXT PRIMARY KEY,\n             short_id              INTEGER,\n             product_id            TEXT NOT NULL,\n             kind                  TEXT NOT NULL,\n             status                TEXT NOT NULL DEFAULT 'active',\n             title                 TEXT NOT NULL,\n             body                  TEXT NOT NULL,\n             keywords              TEXT,\n             related_work_item_id  TEXT,\n             superseded_by         TEXT,\n             created_by            TEXT NOT NULL,\n             created_via           TEXT NOT NULL DEFAULT 'unknown',\n             created_at            TEXT NOT NULL,\n             updated_at            TEXT NOT NULL\n         )"]
["table","products","products","CREATE TABLE products (\n                id TEXT PRIMARY KEY,\n                name TEXT NOT NULL,\n                slug TEXT NOT NULL UNIQUE,\n                description TEXT NOT NULL DEFAULT '',\n                repo_remote_url TEXT,\n                status TEXT NOT NULL,\n                created_at TEXT NOT NULL,\n                updated_at TEXT NOT NULL,\n                last_status_actor TEXT,\n                status_basis TEXT,\n                default_model TEXT,\n                default_driver TEXT,\n                ci_attempt_budget INTEGER NOT NULL DEFAULT 3,\n                dispatch_preamble TEXT,\n                design_guidance TEXT,\n                external_tracker_kind TEXT,\n                external_tracker_config TEXT,\n                design_repo TEXT,\n                worker_branch_prefix TEXT,\n                merge_mechanism TEXT\n            , auto_pr_maintenance_enabled INTEGER NOT NULL DEFAULT 1, docs_repo TEXT, editorial_rules TEXT)"]
["table","progression_actions","progression_actions","CREATE TABLE progression_actions (\n            id TEXT PRIMARY KEY,\n            work_item_id TEXT NOT NULL,\n            execution_id TEXT NOT NULL,\n            proposal_id TEXT NOT NULL,\n            fingerprint TEXT NOT NULL,\n            stuck_kind TEXT NOT NULL,\n            verb TEXT NOT NULL,\n            subject TEXT NOT NULL DEFAULT '',\n            result_ref TEXT,\n            created_at TEXT NOT NULL\n         )"]
["table","progression_ladder","progression_ladder","CREATE TABLE progression_ladder (\n            work_item_id TEXT PRIMARY KEY,\n            reset_at INTEGER NOT NULL DEFAULT 0,\n            reset_rowid INTEGER NOT NULL DEFAULT 0,\n            question_id TEXT,\n            question_reason TEXT,\n            question_filed_at INTEGER,\n            prior_state_json TEXT\n         )"]
["table","progression_network_items","progression_network_items","CREATE TABLE progression_network_items (\n            work_item_id TEXT PRIMARY KEY,\n            execution_id TEXT NOT NULL,\n            host_id TEXT NOT NULL,\n            endpoint TEXT NOT NULL DEFAULT '',\n            failure_class TEXT NOT NULL,\n            failure_excerpt TEXT NOT NULL,\n            verdict TEXT NOT NULL,\n            active INTEGER NOT NULL DEFAULT 1,\n            evidence TEXT NOT NULL DEFAULT '',\n            retries_used INTEGER NOT NULL DEFAULT 0,\n            last_retry_at INTEGER,\n            next_retry_at INTEGER,\n            held_since INTEGER NOT NULL,\n            first_seen_at INTEGER NOT NULL,\n            updated_at INTEGER NOT NULL\n         )"]
["table","progression_question_prior_state","progression_question_prior_state","CREATE TABLE progression_question_prior_state (\n        execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,\n        state_json TEXT NOT NULL\n    )"]
["table","project_plan_proposals","project_plan_proposals","CREATE TABLE project_plan_proposals (\n             design_task_id TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,\n             proposal_id TEXT NOT NULL,\n             submitted_execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n             pr_url TEXT,\n             pr_head_sha TEXT,\n             plan_json TEXT NOT NULL,\n             created_at TEXT NOT NULL,\n             updated_at TEXT NOT NULL\n         , review_status TEXT NOT NULL DEFAULT 'pending', review_round INTEGER NOT NULL DEFAULT 0, review_event_id TEXT, review_verdict TEXT, review_findings_json TEXT NOT NULL DEFAULT '[]', review_summary TEXT, reviewed_at TEXT, reviewed_by TEXT, escalation_question_id TEXT, review_history_json TEXT NOT NULL DEFAULT '[]', review_attempts INTEGER NOT NULL DEFAULT 0, review_last_attempt_at TEXT)"]
["table","project_postmortem_signals","project_postmortem_signals","CREATE TABLE project_postmortem_signals (\n            project_id TEXT PRIMARY KEY REFERENCES projects(id)\n        )"]
["table","project_property_audit","project_property_audit","CREATE TABLE project_property_audit (\n                id          TEXT PRIMARY KEY,\n                project_id  TEXT NOT NULL,\n                property    TEXT NOT NULL,\n                old_value   TEXT,\n                new_value   TEXT,\n                actor       TEXT NOT NULL,\n                changed_at  TEXT NOT NULL\n            , basis TEXT)"]
["table","projects","projects","CREATE TABLE \"projects\" (\n    id TEXT PRIMARY KEY,\n    product_id TEXT NOT NULL REFERENCES products(id),\n    name TEXT NOT NULL,\n    slug TEXT NOT NULL,\n    description TEXT NOT NULL DEFAULT '',\n    goal TEXT NOT NULL DEFAULT '',\n    status TEXT NOT NULL CHECK (status IN ('planned', 'active', 'blocked', 'done', 'archived')),\n    priority TEXT NOT NULL,\n    created_at TEXT NOT NULL,\n    updated_at TEXT NOT NULL,\n    design_doc_repo_remote_url TEXT,\n    design_doc_branch TEXT,\n    design_doc_path TEXT,\n    last_status_actor TEXT NOT NULL DEFAULT 'human',\n    short_id INTEGER\n, status_basis TEXT, parked_at TEXT, parked_by TEXT, parked_reason TEXT, parked_via TEXT)"]
["table","question_promotion_notifications","question_promotion_notifications","CREATE TABLE question_promotion_notifications (work_item_id TEXT PRIMARY KEY)"]
["table","review_driver_events","review_driver_events","CREATE TABLE review_driver_events (\n           id INTEGER PRIMARY KEY, batch_id TEXT NOT NULL REFERENCES pr_review_batches(id) ON DELETE CASCADE,\n           member_id TEXT NOT NULL REFERENCES pr_review_batch_members(id) ON DELETE CASCADE,\n           execution_id TEXT, kind TEXT NOT NULL, summary TEXT NOT NULL, diagnostics TEXT NOT NULL,\n           created_at TEXT NOT NULL)"]
["table","route_decisions","route_decisions","CREATE TABLE route_decisions (\n             id               INTEGER PRIMARY KEY AUTOINCREMENT,\n             execution_id     TEXT    NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n             decided_at       INTEGER NOT NULL,\n             mode             TEXT    NOT NULL,\n             policy_digest    TEXT    NOT NULL,\n             work_class       TEXT    NOT NULL,\n             band             TEXT    NOT NULL,\n             tier             TEXT    NOT NULL,\n             chosen_driver    TEXT,\n             chosen_model     TEXT,\n             chosen_effort    TEXT,\n             basis            TEXT    NOT NULL,\n             legacy_driver    TEXT,\n             wait_reason      TEXT,\n             next_eligible_at INTEGER,\n             launch_outcome   TEXT,\n             trial_key        TEXT,\n             trial_arm        TEXT,\n             snapshot_json    TEXT\n         )"]
["table","run_provider_credits","run_provider_credits","CREATE TABLE run_provider_credits (\n    run_id      TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,\n    session_id  TEXT NOT NULL CHECK (session_id <> ''),\n    turn_id     TEXT NOT NULL DEFAULT '',\n    portion     TEXT NOT NULL CHECK (portion IN ('main', 'auxiliary', 'delegated')),\n    amount      REAL NOT NULL CHECK (amount >= 0),\n    unit        TEXT NOT NULL,\n    source      TEXT NOT NULL,\n    cli_version TEXT,\n    recorded_at TEXT NOT NULL,\n    PRIMARY KEY (run_id, session_id, turn_id, portion)\n) WITHOUT ROWID"]
["table","run_turn_timing_captures","run_turn_timing_captures","CREATE TABLE run_turn_timing_captures (\n            run_id               TEXT PRIMARY KEY NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,\n            subagents_incomplete INTEGER NOT NULL DEFAULT 0 CHECK (subagents_incomplete IN (0, 1)),\n            recorded_at          TEXT NOT NULL\n        ) WITHOUT ROWID"]
["table","run_turn_timings","run_turn_timings","CREATE TABLE run_turn_timings (\n            run_id              TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,\n            transcript_scope    TEXT NOT NULL DEFAULT '',\n            turn_id             TEXT NOT NULL CHECK (turn_id <> ''),\n            provider            TEXT NOT NULL CHECK (provider IN ('claude', 'codex')),\n            parent_turn_id      TEXT,\n            is_nested           INTEGER NOT NULL DEFAULT 0 CHECK (is_nested IN (0, 1)),\n            status              TEXT NOT NULL CHECK (status IN ('open', 'closed_measured', 'closed_untimed')),\n            duration_ms         INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),\n            duration_source     TEXT NOT NULL CHECK (duration_source IN ('native', 'boundary_fallback', 'none')),\n            start_wall_unix_ms  INTEGER,\n            end_wall_unix_ms    INTEGER,\n            recorded_at         TEXT NOT NULL,\n            PRIMARY KEY (run_id, transcript_scope, turn_id)\n        ) WITHOUT ROWID"]
["table","short_id_sequences","short_id_sequences","CREATE TABLE short_id_sequences (\n             product_id  TEXT PRIMARY KEY REFERENCES products(id),\n             next_value  INTEGER NOT NULL DEFAULT 1\n         )"]
["table","sol_failed_work_items","sol_failed_work_items","CREATE TABLE sol_failed_work_items (work_item_id TEXT PRIMARY KEY)"]
["table","sol_pr_outcomes","sol_pr_outcomes","CREATE TABLE sol_pr_outcomes (\n            work_item_id TEXT PRIMARY KEY REFERENCES tasks(id),\n            baseline_head TEXT, first_head TEXT, first_ci TEXT, merged_at TEXT\n         )"]
["table","spoke_applied_writes","spoke_applied_writes","CREATE TABLE spoke_applied_writes (\n            application_key TEXT PRIMARY KEY,\n            host_id TEXT NOT NULL,\n            contract TEXT NOT NULL,\n            accepted INTEGER NOT NULL,\n            reason TEXT NOT NULL,\n            result_json TEXT NOT NULL,\n            created_at_ms INTEGER NOT NULL\n         )"]
["table","spoke_assignments","spoke_assignments","CREATE TABLE spoke_assignments (\n            execution_id          TEXT NOT NULL,\n            assignment_generation INTEGER NOT NULL,\n            run_id                TEXT NOT NULL UNIQUE,\n            spawn_token           TEXT NOT NULL UNIQUE,\n            host_id               TEXT NOT NULL,\n            repo_id               TEXT,\n            workspace_id          TEXT,\n            lease_id              TEXT,\n            display_path          TEXT,\n            pane_pid              INTEGER,\n            in_doubt              INTEGER NOT NULL DEFAULT 0,\n            created_at_ms         INTEGER NOT NULL,\n            resolved_at_ms        INTEGER,\n            resolution            TEXT,\n            PRIMARY KEY (execution_id, assignment_generation)\n         )"]
["table","spoke_custody","spoke_custody","CREATE TABLE spoke_custody (\n            execution_id          TEXT NOT NULL,\n            assignment_generation INTEGER NOT NULL,\n            resource              TEXT NOT NULL,\n            host_id               TEXT NOT NULL,\n            run_id                TEXT NOT NULL,\n            kind                  TEXT NOT NULL,\n            state                 TEXT NOT NULL,\n            path                  TEXT NOT NULL DEFAULT '',\n            materialized          INTEGER NOT NULL DEFAULT 0,\n            total_bytes           INTEGER,\n            artifact_kind         INTEGER,\n            expected_digest       TEXT,\n            metadata_json         TEXT,\n            caught_up             INTEGER NOT NULL DEFAULT 0,\n            reason                TEXT,\n            source_sequence       INTEGER NOT NULL DEFAULT 0,\n            created_at_ms         INTEGER NOT NULL,\n            updated_at_ms         INTEGER NOT NULL,\n            PRIMARY KEY (execution_id, assignment_generation, resource)\n         )"]
["table","spoke_effects","spoke_effects","CREATE TABLE spoke_effects (\n            host_id       TEXT NOT NULL,\n            journal_id    TEXT NOT NULL,\n            sequence      INTEGER NOT NULL,\n            effect_kind   TEXT NOT NULL,\n            effect_key    TEXT NOT NULL,\n            state         TEXT NOT NULL,\n            payload       BLOB NOT NULL,\n            attempts      INTEGER NOT NULL DEFAULT 0,\n            rejections    INTEGER NOT NULL DEFAULT 0,\n            last_error    TEXT,\n            created_at_ms INTEGER NOT NULL,\n            updated_at_ms INTEGER NOT NULL,\n            PRIMARY KEY (host_id, journal_id, sequence, effect_kind, effect_key)\n         )"]
["table","spoke_ingress","spoke_ingress","CREATE TABLE spoke_ingress (\n            host_id        TEXT NOT NULL,\n            journal_id     TEXT NOT NULL,\n            sequence       INTEGER NOT NULL,\n            frame          BLOB NOT NULL,\n            epoch          INTEGER NOT NULL,\n            features       TEXT NOT NULL,\n            observed_at_ms INTEGER NOT NULL,\n            PRIMARY KEY (host_id, journal_id, sequence)\n         )"]
["table","spoke_journals","spoke_journals","CREATE TABLE spoke_journals (\n            host_id    TEXT PRIMARY KEY,\n            journal_id TEXT NOT NULL,\n            generation INTEGER NOT NULL DEFAULT 0,\n            received   INTEGER NOT NULL DEFAULT 0,\n            record_count   INTEGER NOT NULL DEFAULT 0,\n            byte_count     INTEGER NOT NULL DEFAULT 0,\n            pruned_through INTEGER NOT NULL DEFAULT 0\n         )"]
["table","spoke_pane_observations","spoke_pane_observations","CREATE TABLE spoke_pane_observations (\n            execution_id          TEXT NOT NULL,\n            assignment_generation INTEGER NOT NULL,\n            host_id               TEXT NOT NULL,\n            life                  INTEGER NOT NULL,\n            session               TEXT NOT NULL,\n            pane_id               TEXT NOT NULL,\n            pid                   INTEGER NOT NULL,\n            exit_code             INTEGER,\n            boot_id               TEXT NOT NULL,\n            source_sequence       INTEGER NOT NULL,\n            observed_at_ms        INTEGER NOT NULL,\n            PRIMARY KEY (execution_id, assignment_generation)\n         )"]
["table","spoke_projection","spoke_projection","CREATE TABLE spoke_projection (\n            host_id    TEXT PRIMARY KEY,\n            journal_id TEXT NOT NULL,\n            applied    INTEGER NOT NULL DEFAULT 0\n         , halt_reason TEXT, stall_reason TEXT, stalled_since_ms INTEGER)"]
["table","spoke_turn_state","spoke_turn_state","CREATE TABLE spoke_turn_state (\n            execution_id          TEXT PRIMARY KEY,\n            assignment_generation INTEGER NOT NULL,\n            parked                INTEGER NOT NULL\n         )"]
["table","sqlite_sequence","sqlite_sequence","CREATE TABLE sqlite_sequence(name,seq)"]
["table","task_auto_stop_ack","task_auto_stop_ack","CREATE TABLE task_auto_stop_ack (\n            work_item_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,\n            acked_audit_id INTEGER NOT NULL,\n            acked_at TEXT NOT NULL,\n            acked_by TEXT NOT NULL\n        )"]
["table","task_blocked_signals","task_blocked_signals","CREATE TABLE task_blocked_signals (\n             work_item_id  TEXT NOT NULL,\n             reason        TEXT NOT NULL,\n             attempt_id    TEXT,\n             created_at    TEXT NOT NULL,\n             cleared_at    TEXT,\n             PRIMARY KEY (work_item_id, reason)\n         )"]
["table","task_status_audit","task_status_audit","CREATE TABLE task_status_audit (\n            id INTEGER PRIMARY KEY AUTOINCREMENT,\n            work_item_id TEXT NOT NULL,\n            property TEXT NOT NULL,\n            old_value TEXT,\n            new_value TEXT,\n            actor TEXT NOT NULL,\n            changed_at TEXT NOT NULL,\n            basis TEXT NOT NULL,\n            age_is_lower_bound INTEGER NOT NULL DEFAULT 0\n        , operation_id TEXT, reason_code TEXT, detail TEXT, execution_id TEXT, failure_stamp TEXT, failure_error TEXT, execution_ever_ran INTEGER, item_ever_ran INTEGER)"]
["table","task_status_audit_context","task_status_audit_context","CREATE TABLE task_status_audit_context (\n            singleton INTEGER PRIMARY KEY CHECK(singleton = 1) DEFAULT 1,\n            basis TEXT NOT NULL, actor TEXT NOT NULL\n        , reason_code TEXT, detail TEXT)"]
["table","task_status_audit_operation","task_status_audit_operation","CREATE TABLE task_status_audit_operation (\n            singleton INTEGER PRIMARY KEY CHECK(singleton = 1) DEFAULT 1,\n            operation_id TEXT NOT NULL\n        )"]
["table","task_stuck_daily_snapshots","task_stuck_daily_snapshots","CREATE TABLE task_stuck_daily_snapshots (\n            day INTEGER PRIMARY KEY,\n            report_json TEXT NOT NULL\n         )"]
["table","task_targets","task_targets","CREATE TABLE task_targets (\n             id         TEXT PRIMARY KEY,\n             task_id    TEXT NOT NULL REFERENCES tasks(id),\n             kind       TEXT NOT NULL CHECK (kind IN ('file', 'symbol')),\n             value      TEXT NOT NULL,\n             created_at TEXT NOT NULL\n         )"]
["table","tasks","tasks","CREATE TABLE \"tasks\" (\n    id TEXT PRIMARY KEY,\n    product_id TEXT NOT NULL REFERENCES products(id),\n    project_id TEXT REFERENCES projects(id),\n    kind TEXT NOT NULL,\n    name TEXT NOT NULL,\n    description TEXT NOT NULL DEFAULT '',\n    status TEXT NOT NULL CHECK (status IN ('todo', 'active', 'blocked', 'in_review', 'done', 'archived')),\n    ordinal INTEGER,\n    pr_url TEXT,\n    deleted_at TEXT,\n    created_at TEXT NOT NULL,\n    updated_at TEXT NOT NULL,\n    autostart INTEGER NOT NULL DEFAULT 1,\n    deferred INTEGER NOT NULL DEFAULT 0,\n    human_driven INTEGER NOT NULL DEFAULT 0,\n    design_reasoning_effort_xhigh INTEGER NOT NULL DEFAULT 0,\n    completion_summary TEXT,\n    priority TEXT NOT NULL DEFAULT 'medium',\n    repo_remote_url TEXT,\n    created_via TEXT NOT NULL DEFAULT 'unknown',\n    effort_level TEXT,\n    model_override TEXT,\n    reasoning TEXT,\n    driver TEXT,\n    ci_attempt_budget INTEGER,\n    ci_attempts_used INTEGER NOT NULL DEFAULT 0,\n    external_ref_kind TEXT,\n    external_ref_canonical_id TEXT,\n    external_ref_raw TEXT,\n    external_ref_synced_at TEXT,\n    external_ref_unbound_at TEXT,\n    last_status_actor TEXT NOT NULL DEFAULT 'human',\n    blocked_reason TEXT,\n    blocked_attempt_id TEXT,\n    doc_repo_remote_url TEXT,\n    doc_branch TEXT,\n    doc_path TEXT,\n    short_id INTEGER,\n    ci_required_state TEXT,\n    review_required_state TEXT,\n    ci_required_detail TEXT,\n    review_required_detail TEXT,\n    pr_state_polled_at TEXT,\n    merge_queue_state TEXT,\n    pr_mergeable_state TEXT,\n    parent_task_id TEXT,\n    external_ref_upstream_title TEXT,\n    external_ref_upstream_body TEXT,\n    external_ref_upstream_checksum TEXT,\n    external_ref_boss_checksum TEXT,\n    review_cycle INTEGER NOT NULL DEFAULT 0,\n    last_reviewed_sha TEXT,\n    origin_task_short_id INTEGER,\n    origin_pr_number INTEGER,\n    completed_at TEXT,\n    planner_run_id TEXT,\n    archived_by TEXT,\n    archived_at TEXT,\n    archived_reason TEXT,\n    dispatch_failed_reason TEXT,\n    dispatch_failed_error TEXT,\n    dispatch_failed_at TEXT,\n    merge_queue_detail TEXT,\n    blocked_detail TEXT,\n    effort_matched_rule TEXT,\n    effort_reasons TEXT,\n    pr_merge_state_status TEXT,\n    pr_head_sha TEXT,\n    pr_status_observed_at TEXT,\n    tags TEXT NOT NULL DEFAULT '[]'\n, pr_updated_at TEXT, critical_set_by TEXT, critical_set_at TEXT, parked_at TEXT, parked_by TEXT, parked_reason TEXT, parked_via TEXT, progression_grace_waived_at TEXT, explicitly_launched INTEGER NOT NULL DEFAULT 0, github_dequeue_reason TEXT, github_dequeue_pr_url TEXT, github_dequeue_at INTEGER, pr_head_observation_generation INTEGER NOT NULL DEFAULT 0, github_dequeue_head_sha TEXT, ci_fix_intent INTEGER NOT NULL DEFAULT 0, ci_fix_target_head_sha TEXT, ci_fix_target_attempt_id TEXT, source_automation_id TEXT, ci_observed_head_sha TEXT, revision_delivered_at TEXT)"]
["table","trunk_merge_intents","trunk_merge_intents","CREATE TABLE trunk_merge_intents (\n             id                   TEXT PRIMARY KEY,\n             work_item_id         TEXT NOT NULL,\n             pr_url               TEXT NOT NULL,\n             pr_number            INTEGER NOT NULL,\n             repo                 TEXT NOT NULL,\n             target_branch        TEXT NOT NULL,\n             status               TEXT NOT NULL,\n             last_trunk_state     TEXT,\n             last_trunk_state_at  TEXT,\n             submit_count         INTEGER NOT NULL DEFAULT 1,\n             created_at           TEXT NOT NULL\n         , adopted_at_head_sha TEXT, adopted_at_check_completed_at TEXT)"]
["table","utility_call_usage","utility_call_usage","CREATE TABLE utility_call_usage (\n            id INTEGER PRIMARY KEY AUTOINCREMENT,\n            call_id TEXT NOT NULL UNIQUE,\n            utility_task TEXT NOT NULL,\n            provider TEXT NOT NULL,\n            model TEXT NOT NULL,\n            created_at INTEGER NOT NULL,\n            recorded_at INTEGER NOT NULL,\n            input_tokens INTEGER,\n            output_tokens INTEGER,\n            cache_read_tokens INTEGER,\n            cache_creation_tokens INTEGER,\n            cache_creation_5m_tokens INTEGER,\n            cache_creation_1h_tokens INTEGER,\n            usage_unavailable TEXT,\n            owner_task_id TEXT,\n            source_execution_id TEXT,\n            family_root_id TEXT,\n            experiment_arms TEXT\n        )"]
["table","work_attachments","work_attachments","CREATE TABLE work_attachments (\n             id             TEXT PRIMARY KEY,\n             execution_id   TEXT NOT NULL,\n             work_item_id   TEXT NOT NULL,\n             caption        TEXT NOT NULL DEFAULT '',\n             content_digest TEXT NOT NULL,\n             media_type     TEXT NOT NULL,\n             pixel_width    INTEGER NOT NULL,\n             pixel_height   INTEGER NOT NULL,\n             size_bytes     INTEGER NOT NULL,\n             source_name    TEXT NOT NULL,\n             created_at     TEXT NOT NULL,\n             reclaimed_at   TEXT,\n             UNIQUE (execution_id, content_digest)\n         )"]
["table","work_attention_items","work_attention_items","CREATE TABLE work_attention_items (\n                id TEXT PRIMARY KEY,\n                execution_id TEXT REFERENCES work_executions(id) ON DELETE CASCADE,\n                work_item_id TEXT,\n                kind TEXT NOT NULL,\n                status TEXT NOT NULL,\n                title TEXT NOT NULL,\n                body_markdown TEXT NOT NULL,\n                created_at TEXT NOT NULL,\n                resolved_at TEXT,\n                converted_task_id TEXT,\n                last_raised_at TEXT, bound_pr_url_at_raise TEXT,\n                CHECK (\n                    (execution_id IS NOT NULL AND work_item_id IS NULL)\n                    OR (execution_id IS NULL AND work_item_id IS NOT NULL)\n                )\n            )"]
["table","work_capability_requirements","work_capability_requirements","CREATE TABLE work_capability_requirements (\n             subject_kind TEXT NOT NULL,\n             subject_id   TEXT NOT NULL,\n             capability   TEXT NOT NULL,\n             PRIMARY KEY (subject_kind, subject_id, capability)\n         )"]
["table","work_comments","work_comments","CREATE TABLE work_comments (\n             id                            TEXT PRIMARY KEY,\n             artifact_kind                 TEXT NOT NULL,\n             artifact_id                   TEXT NOT NULL,\n             doc_version                   TEXT NOT NULL,\n             anchor_json                   TEXT NOT NULL,\n             body                          TEXT NOT NULL,\n             author                        TEXT NOT NULL,\n             status                        TEXT NOT NULL,\n             status_actor                  TEXT,\n             last_resolved_with            TEXT,\n             plain_text_projection_version INTEGER NOT NULL DEFAULT 0,\n             created_at                    TEXT NOT NULL,\n             updated_at                    TEXT NOT NULL,\n             dismissed_at                  TEXT\n         , intent TEXT, intent_confidence REAL, intent_classified_at TEXT, intent_overridden_by TEXT, revise_task_id TEXT, intent_classification_failed_at TEXT, intent_classification_error TEXT, reopened_at TEXT, guide_version_id TEXT REFERENCES pr_review_guide_versions(id), guide_context_json TEXT)"]
["table","work_executions","work_executions","CREATE TABLE work_executions (\n                id TEXT PRIMARY KEY,\n                work_item_id TEXT NOT NULL,\n                kind TEXT NOT NULL,\n                status TEXT NOT NULL,\n                repo_remote_url TEXT NOT NULL,\n                cube_repo_id TEXT,\n                cube_lease_id TEXT,\n                cube_workspace_id TEXT,\n                workspace_path TEXT,\n                priority INTEGER NOT NULL DEFAULT 0,\n                preferred_workspace_id TEXT,\n                created_at TEXT NOT NULL,\n                started_at TEXT,\n                finished_at TEXT\n            , worker_branch_prefix TEXT, pre_start_failure_count INTEGER NOT NULL DEFAULT 0, dispatch_not_before TEXT, pr_url TEXT, pr_head_before TEXT, pr_head_after TEXT, pr_body_before TEXT, metadata_fix_confirmed_at TEXT, pinned_host_id TEXT, host_id TEXT, prefer_is_soft INTEGER NOT NULL DEFAULT 0, transient_failure_count INTEGER NOT NULL DEFAULT 0, allow_dirty INTEGER NOT NULL DEFAULT 0, branch_naming TEXT, dispatch_wait_reason TEXT, dispatch_wait_since TEXT, stop_seen INTEGER NOT NULL DEFAULT 0, revision_stop_contributed_head TEXT, pr_title_before TEXT, driver_runtime_state TEXT, driver TEXT, model TEXT, effort_level TEXT, pr_head_baseline_absorbed INTEGER NOT NULL DEFAULT 0, run_done_declared_at TEXT, run_done_outcome TEXT, run_undeclared_at TEXT, last_error TEXT, dispatch_wait_blocker_id TEXT, progression_neighbourhood TEXT, preserved_change_id TEXT, preserved_commit_id TEXT, preserved_commit_count INTEGER, operator_forced_admission INTEGER NOT NULL DEFAULT 0, lease_confirmed_at_millis INTEGER, cube_lease_generation INTEGER, created_via TEXT, progression_disposition TEXT, dispatch_not_before_source TEXT, launch_failed INTEGER NOT NULL DEFAULT 0, force_launched INTEGER NOT NULL DEFAULT 0, cancel_source TEXT, cancel_actor TEXT, cancel_reason TEXT, superseded_by_pr TEXT, experiment_arms TEXT, owner_task_id TEXT, explicit_start_queued INTEGER NOT NULL DEFAULT 0, terminal_cause TEXT, provider_resume_id TEXT, owner_started_at TEXT, last_failed_command TEXT, effort_value TEXT, effort_source TEXT, pr_head_recorded_at TEXT, completion_source TEXT)"]
["table","work_item_creation_provenance","work_item_creation_provenance","CREATE TABLE work_item_creation_provenance (\n             work_item_id              TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE ON UPDATE CASCADE,\n             creator_actor             TEXT NOT NULL,\n             created_via               TEXT NOT NULL,\n             source_kind               TEXT,\n             source_work_item_id       TEXT,\n             source_execution_id       TEXT,\n             source_pr_url             TEXT,\n             source_pr_number          INTEGER,\n             gatekeeper_event_id       TEXT,\n             handled_work_item_id      TEXT,\n             coordinator_session_id    TEXT,\n             coordinator_generation_id TEXT,\n             coordinator_message_id    TEXT,\n             coordinator_sent_at       TEXT,\n             coordinator_transport     TEXT,\n             reason                    TEXT,\n             recorded_at               TEXT NOT NULL\n         )"]
["table","work_item_creation_triggers","work_item_creation_triggers","CREATE TABLE work_item_creation_triggers (\n             work_item_id TEXT PRIMARY KEY,\n             kind         TEXT NOT NULL,\n             trigger_json TEXT NOT NULL,\n             recorded_at  TEXT NOT NULL\n         )"]
["table","work_item_dependencies","work_item_dependencies","CREATE TABLE work_item_dependencies (\n                dependent_id     TEXT NOT NULL,\n                prerequisite_id  TEXT NOT NULL,\n                relation         TEXT NOT NULL DEFAULT 'blocks',\n                created_at       TEXT NOT NULL,\n                PRIMARY KEY (dependent_id, prerequisite_id, relation),\n                CHECK (dependent_id <> prerequisite_id)\n            )"]
["table","work_item_file_count_allowances","work_item_file_count_allowances","CREATE TABLE work_item_file_count_allowances (\n             id INTEGER PRIMARY KEY AUTOINCREMENT,\n             work_item_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,\n             files INTEGER NOT NULL,\n             file_limit INTEGER NOT NULL,\n             execution_id TEXT NOT NULL,\n             recorded_at TEXT NOT NULL\n         )"]
["table","work_item_target_repo","work_item_target_repo","CREATE TABLE work_item_target_repo (\n             work_item_id        TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE ON UPDATE CASCADE,\n             repo_remote_url     TEXT NOT NULL,\n             declared_by         TEXT NOT NULL,\n             gatekeeper_event_id TEXT,\n             declared_at         TEXT NOT NULL\n         )"]
["table","work_runs","work_runs","CREATE TABLE work_runs (\n                id TEXT PRIMARY KEY,\n                execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n                agent_id TEXT NOT NULL,\n                status TEXT NOT NULL,\n                error_text TEXT,\n                result_summary TEXT,\n                transcript_path TEXT,\n                artifacts_path TEXT,\n                created_at TEXT NOT NULL,\n                started_at TEXT,\n                liveness_anchor_at TEXT,\n                finished_at TEXT,\n                host_id TEXT NOT NULL DEFAULT 'local',\n                cube_workspace_id TEXT,\n                remote_pid INTEGER,\n                shell_pid INTEGER,\n                tmux_server_label TEXT,\n                tmux_session_name TEXT,\n                tmux_spawn_token TEXT,\n                tmux_spawn_state TEXT,\n                tmux_pane_pid INTEGER,\n                tmux_hosted INTEGER NOT NULL DEFAULT 0,\n                tmux_observed_pane_dead INTEGER,\n                tmux_observed_pane_dead_status TEXT,\n                tmux_observed_session_name TEXT,\n                tmux_pane_observation TEXT\n            , progress_session_id TEXT, model TEXT, output_tokens INTEGER, input_tokens INTEGER, cache_creation_tokens INTEGER, cache_read_tokens INTEGER, cache_creation_5m_tokens INTEGER, cache_creation_1h_tokens INTEGER, rounds INTEGER, agent_active_ms INTEGER, turn_boundary_at TEXT, progress_ingress_checkpoint TEXT, semantic_progress_at TEXT, semantic_tool_condition TEXT, tmux_pane_observation_at TEXT, persona TEXT, persona_lease_active INTEGER NOT NULL DEFAULT 0\n             CHECK (persona_lease_active IN (0, 1)), semantic_turn_condition TEXT, prompt_confirmed INTEGER, usage_unavailable TEXT DEFAULT 'No provider token usage observed', first_call_context_tokens INTEGER, first_call_cache_write_tokens INTEGER, peak_context_tokens INTEGER, compactions INTEGER, tool_calls_json TEXT, experiment_matches TEXT, provider_credits REAL, provider_credit_unit TEXT, provider_credit_provenance TEXT, usage_updated_at INTEGER)"]
["table","worker_launch_evidence","worker_launch_evidence","CREATE TABLE worker_launch_evidence (\n            id INTEGER PRIMARY KEY AUTOINCREMENT,\n            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n            run_id TEXT,\n            driver TEXT NOT NULL,\n            model TEXT NOT NULL,\n            transport TEXT NOT NULL,\n            created_at TEXT NOT NULL,\n            prompt TEXT,\n            prompt_bytes INTEGER NOT NULL,\n            arms TEXT,\n            applications TEXT NOT NULL,\n            prompt_pruned_at TEXT,\n            instruction_payload TEXT,\n            instruction_payloads TEXT,\n            experiment_directives TEXT,\n            launch_options TEXT\n        )"]
["table","worker_proposals","worker_proposals","CREATE TABLE worker_proposals (\n             id              TEXT PRIMARY KEY,\n             execution_id    TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n             work_item_id    TEXT,\n             kind            TEXT NOT NULL,\n             payload_json    TEXT NOT NULL,\n             idempotency_key TEXT NOT NULL,\n             state           TEXT NOT NULL DEFAULT 'proposed',\n             decided_by      TEXT,\n             decision_reason TEXT,\n             applied_ref     TEXT,\n             created_at      TEXT NOT NULL,\n             decided_at      TEXT, no_op_completion_ready INTEGER NOT NULL DEFAULT 0,\n             UNIQUE (execution_id, idempotency_key)\n         )"]
["trigger","auto_merge_decision_guard_revision","tasks","CREATE TRIGGER auto_merge_decision_guard_revision\n         AFTER INSERT ON tasks\n         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL\n         BEGIN\n            INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)\n            SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'non_remediation_revision', intent_id, 'Automatic merge ended: a revision started. The new head must qualify again.'\n            FROM auto_merge_current WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';\n            UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')\n            WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';\n         END"]
["trigger","auto_merge_decision_guard_revision_state","tasks","CREATE TRIGGER auto_merge_decision_guard_revision_state\n             AFTER UPDATE OF status ON tasks WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL AND NEW.status IS NOT OLD.status\n             BEGIN\n                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)\n                SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'non_remediation_revision', intent_id, 'Automatic merge ended: a revision started. The new head must qualify again.'\n                FROM auto_merge_current WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';\n                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')\n                WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';\n                UPDATE merge_intents SET status = 'invalidated', reason = 'non_remediation_revision',\n                    detail = 'Automatic merge ended: a revision started. The new head must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL\n                WHERE work_item_id = NEW.parent_task_id AND status = 'active' AND origin = 'automatic';\n             END"]
["trigger","auto_merge_decision_guard_task","tasks","CREATE TRIGGER auto_merge_decision_guard_task\n         AFTER UPDATE OF status, blocked_reason, pr_url, parked_at, deleted_at, review_required_state, pr_head_sha ON tasks\n         WHEN NEW.status != 'in_review' OR NEW.pr_url IS NOT OLD.pr_url OR NEW.parked_at IS NOT NULL OR NEW.deleted_at IS NOT NULL OR NEW.review_required_state = 'changes_requested' OR NEW.pr_head_sha IS NOT OLD.pr_head_sha\n         BEGIN\n            INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)\n            SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'task_changed', intent_id,\n                   'Automatic merge ended: the task or PR changed. It must qualify again.'\n            FROM auto_merge_current WHERE work_item_id = NEW.id AND status = 'proposed';\n            UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')\n            WHERE work_item_id = NEW.id AND status = 'proposed';\n            UPDATE merge_intents SET status = 'invalidated', reason = 'blocked',\n                detail = 'Automatic merge ended: this item became blocked. It must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL\n            WHERE work_item_id = NEW.id AND status = 'active' AND origin = 'automatic'\n              AND NEW.status = 'blocked'\n              AND COALESCE(NEW.blocked_reason, '') IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted')\n              AND NEW.deleted_at IS NULL\n              AND NEW.pr_url IS OLD.pr_url\n              AND NEW.pr_head_sha IS OLD.pr_head_sha\n              AND NEW.parked_at IS NULL\n              AND COALESCE(NEW.review_required_state, '') != 'changes_requested';\n         END"]
["trigger","auto_merge_decision_guard_writer","work_executions","CREATE TRIGGER auto_merge_decision_guard_writer\n             AFTER INSERT ON work_executions WHEN NEW.kind NOT IN ('pr_review', 'pr_review_guide', 'progression')\n             BEGIN\n                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)\n                SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'changed_outside_remediation', intent_id, 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.'\n                FROM auto_merge_current WHERE work_item_id = NEW.work_item_id AND status = 'proposed';\n                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')\n                WHERE work_item_id = NEW.work_item_id AND status = 'proposed';\n                UPDATE merge_intents SET status = 'invalidated', reason = 'changed_outside_remediation',\n                    detail = 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL\n                WHERE work_item_id = NEW.work_item_id AND status = 'active' AND origin = 'automatic';\n             END"]
["trigger","auto_merge_decision_guard_writer_state","work_executions","CREATE TRIGGER auto_merge_decision_guard_writer_state\n             AFTER UPDATE OF status, finished_at, pr_head_after ON work_executions WHEN NEW.kind NOT IN ('pr_review', 'pr_review_guide', 'progression') AND (NEW.status IS NOT OLD.status OR NEW.finished_at IS NOT OLD.finished_at OR NEW.pr_head_after IS NOT OLD.pr_head_after)\n             BEGIN\n                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)\n                SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'changed_outside_remediation', intent_id, 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.'\n                FROM auto_merge_current WHERE work_item_id = NEW.work_item_id AND status = 'proposed';\n                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')\n                WHERE work_item_id = NEW.work_item_id AND status = 'proposed';\n                UPDATE merge_intents SET status = 'invalidated', reason = 'changed_outside_remediation',\n                    detail = 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL\n                WHERE work_item_id = NEW.work_item_id AND status = 'active' AND origin = 'automatic';\n             END"]
["trigger","auto_merge_intent_lifecycle","merge_intents","CREATE TRIGGER auto_merge_intent_lifecycle\n         AFTER UPDATE OF status ON merge_intents\n         WHEN OLD.status = 'active'\n          AND NEW.origin = 'automatic'\n          AND NEW.decision_id IS NOT NULL\n          AND NEW.status IS NOT OLD.status\n          AND EXISTS (\n              SELECT 1 FROM auto_merge_current\n              WHERE decision_id = NEW.decision_id\n                AND status IN ('proposed', 'accepted', 'armed')\n          )\n         BEGIN\n            INSERT INTO auto_merge_decision_lifecycle\n                (decision_id, event, at, reason, intent_id, detail)\n            VALUES (\n                NEW.decision_id,\n                CASE NEW.status\n                    WHEN 'merged' THEN 'merged'\n                    WHEN 'superseded' THEN 'revoked'\n                    ELSE 'invalidated'\n                END,\n                strftime('%s', 'now'),\n                NEW.reason,\n                NEW.id,\n                NEW.detail\n            );\n            UPDATE auto_merge_current SET\n                status = CASE NEW.status\n                    WHEN 'merged' THEN 'merged'\n                    WHEN 'superseded' THEN 'revoked'\n                    ELSE 'invalidated'\n                END,\n                intent_id = CASE WHEN NEW.status = 'merged' THEN NEW.id ELSE intent_id END,\n                updated_at = strftime('%s', 'now')\n            WHERE decision_id = NEW.decision_id\n              AND status IN ('proposed', 'accepted', 'armed');\n         END"]
["trigger","board_changes_attention_groups_DELETE","attention_groups","CREATE TRIGGER board_changes_attention_groups_DELETE AFTER DELETE ON attention_groups BEGIN INSERT INTO board_changes(source) VALUES ('attention_groups'); END"]
["trigger","board_changes_attention_groups_INSERT","attention_groups","CREATE TRIGGER board_changes_attention_groups_INSERT AFTER INSERT ON attention_groups BEGIN INSERT INTO board_changes(source) VALUES ('attention_groups'); END"]
["trigger","board_changes_attention_groups_UPDATE","attention_groups","CREATE TRIGGER board_changes_attention_groups_UPDATE AFTER UPDATE ON attention_groups BEGIN INSERT INTO board_changes(source) VALUES ('attention_groups'); END"]
["trigger","board_changes_attentions_DELETE","attentions","CREATE TRIGGER board_changes_attentions_DELETE AFTER DELETE ON attentions BEGIN INSERT INTO board_changes(source) VALUES ('attentions'); END"]
["trigger","board_changes_attentions_INSERT","attentions","CREATE TRIGGER board_changes_attentions_INSERT AFTER INSERT ON attentions BEGIN INSERT INTO board_changes(source) VALUES ('attentions'); END"]
["trigger","board_changes_attentions_UPDATE","attentions","CREATE TRIGGER board_changes_attentions_UPDATE AFTER UPDATE ON attentions BEGIN INSERT INTO board_changes(source) VALUES ('attentions'); END"]
["trigger","board_changes_automations_provenance_DELETE","automations","CREATE TRIGGER board_changes_automations_provenance_DELETE\n             AFTER DELETE ON automations BEGIN\n             INSERT INTO board_changes(source) VALUES ('automations');\n             END"]
["trigger","board_changes_automations_provenance_UPDATE","automations","CREATE TRIGGER board_changes_automations_provenance_UPDATE\n             AFTER UPDATE OF name ON automations BEGIN\n             INSERT INTO board_changes(source) VALUES ('automations');\n             END"]
["trigger","board_changes_board_runtime_epoch_DELETE","board_runtime_epoch","CREATE TRIGGER board_changes_board_runtime_epoch_DELETE AFTER DELETE ON board_runtime_epoch BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'board_runtime_epoch' WHERE OLD.work_item_id IS NOT NULL; END"]
["trigger","board_changes_board_runtime_epoch_INSERT","board_runtime_epoch","CREATE TRIGGER board_changes_board_runtime_epoch_INSERT AFTER INSERT ON board_runtime_epoch BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'board_runtime_epoch' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_board_runtime_epoch_UPDATE","board_runtime_epoch","CREATE TRIGGER board_changes_board_runtime_epoch_UPDATE AFTER UPDATE ON board_runtime_epoch BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'board_runtime_epoch' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'board_runtime_epoch' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_bound","board_changes","CREATE TRIGGER board_changes_bound AFTER INSERT ON board_changes\n         BEGIN DELETE FROM board_changes WHERE sequence <= NEW.sequence - 4096; END"]
["trigger","board_changes_ci_remediations_DELETE","ci_remediations","CREATE TRIGGER board_changes_ci_remediations_DELETE\n             AFTER DELETE ON ci_remediations BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT OLD.work_item_id, 'ci_remediations' WHERE OLD.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_ci_remediations_INSERT","ci_remediations","CREATE TRIGGER board_changes_ci_remediations_INSERT\n             AFTER INSERT ON ci_remediations BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT NEW.work_item_id, 'ci_remediations' WHERE NEW.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_ci_remediations_UPDATE","ci_remediations","CREATE TRIGGER board_changes_ci_remediations_UPDATE\n             AFTER UPDATE OF work_item_id, pr_url, head_sha_at_trigger, status, failure_reason ON ci_remediations BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT value, 'ci_remediations' FROM (\n               WITH affected(value) AS (\n                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id\n               ) SELECT value FROM affected\n             ) WHERE value IS NOT NULL;\n             END"]
["trigger","board_changes_conflict_resolutions_DELETE","conflict_resolutions","CREATE TRIGGER board_changes_conflict_resolutions_DELETE\n             AFTER DELETE ON conflict_resolutions BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT OLD.work_item_id, 'conflict_resolutions' WHERE OLD.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_conflict_resolutions_INSERT","conflict_resolutions","CREATE TRIGGER board_changes_conflict_resolutions_INSERT\n             AFTER INSERT ON conflict_resolutions BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT NEW.work_item_id, 'conflict_resolutions' WHERE NEW.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_conflict_resolutions_UPDATE","conflict_resolutions","CREATE TRIGGER board_changes_conflict_resolutions_UPDATE\n             AFTER UPDATE OF work_item_id, status, revision_task_id ON conflict_resolutions BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT value, 'conflict_resolutions' FROM (\n               WITH affected(value) AS (\n                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id\n               ) SELECT value FROM affected\n             ) WHERE value IS NOT NULL;\n             END"]
["trigger","board_changes_gatekeeper_actions_provenance_DELETE","gatekeeper_actions","CREATE TRIGGER board_changes_gatekeeper_actions_provenance_DELETE\n             AFTER DELETE ON gatekeeper_actions\n             WHEN OLD.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')\n             BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT OLD.target_id, 'gatekeeper_actions' WHERE OLD.target_id IS NOT NULL;\n             END"]
["trigger","board_changes_gatekeeper_actions_provenance_INSERT","gatekeeper_actions","CREATE TRIGGER board_changes_gatekeeper_actions_provenance_INSERT\n             AFTER INSERT ON gatekeeper_actions\n             WHEN NEW.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')\n             BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT NEW.target_id, 'gatekeeper_actions' WHERE NEW.target_id IS NOT NULL;\n             END"]
["trigger","board_changes_gatekeeper_events_provenance_DELETE","gatekeeper_events","CREATE TRIGGER board_changes_gatekeeper_events_provenance_DELETE\n                 AFTER DELETE ON gatekeeper_events BEGIN\n                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM (SELECT OLD.id AS id);\n                 END"]
["trigger","board_changes_gatekeeper_events_provenance_INSERT","gatekeeper_events","CREATE TRIGGER board_changes_gatekeeper_events_provenance_INSERT\n                 AFTER INSERT ON gatekeeper_events BEGIN\n                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM (SELECT NEW.id AS id);\n                 END"]
["trigger","board_changes_gatekeeper_events_provenance_UPDATE","gatekeeper_events","CREATE TRIGGER board_changes_gatekeeper_events_provenance_UPDATE\n                 AFTER UPDATE ON gatekeeper_events BEGIN\n                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM (SELECT OLD.id AS id UNION SELECT NEW.id);\n                 END"]
["trigger","board_changes_ideas_DELETE","ideas","CREATE TRIGGER board_changes_ideas_DELETE AFTER DELETE ON ideas BEGIN INSERT INTO board_changes(source) VALUES ('ideas'); END"]
["trigger","board_changes_ideas_INSERT","ideas","CREATE TRIGGER board_changes_ideas_INSERT AFTER INSERT ON ideas BEGIN INSERT INTO board_changes(source) VALUES ('ideas'); END"]
["trigger","board_changes_ideas_UPDATE","ideas","CREATE TRIGGER board_changes_ideas_UPDATE AFTER UPDATE ON ideas BEGIN INSERT INTO board_changes(source) VALUES ('ideas'); END"]
["trigger","board_changes_merge_conflict_owed_fixes_INSERT","merge_conflict_owed_fixes","CREATE TRIGGER board_changes_merge_conflict_owed_fixes_INSERT\n                 AFTER INSERT ON merge_conflict_owed_fixes BEGIN\n                 INSERT INTO board_changes(item_id, source)\n                 SELECT work_item_id, 'merge_conflict_owed_fixes' FROM merge_intents\n                  WHERE id = NEW.merge_intent_id;\n                 END"]
["trigger","board_changes_merge_conflict_owed_fixes_UPDATE","merge_conflict_owed_fixes","CREATE TRIGGER board_changes_merge_conflict_owed_fixes_UPDATE\n                 AFTER UPDATE ON merge_conflict_owed_fixes BEGIN\n                 INSERT INTO board_changes(item_id, source)\n                 SELECT work_item_id, 'merge_conflict_owed_fixes' FROM merge_intents\n                  WHERE id = NEW.merge_intent_id;\n                 END"]
["trigger","board_changes_merge_intents_DELETE","merge_intents","CREATE TRIGGER board_changes_merge_intents_DELETE\n             AFTER DELETE ON merge_intents BEGIN\n             INSERT INTO board_changes(item_id, source) VALUES (OLD.work_item_id, 'merge_intents');\n             END"]
["trigger","board_changes_merge_intents_INSERT","merge_intents","CREATE TRIGGER board_changes_merge_intents_INSERT\n             AFTER INSERT ON merge_intents BEGIN\n             INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'merge_intents');\n             END"]
["trigger","board_changes_merge_intents_UPDATE","merge_intents","CREATE TRIGGER board_changes_merge_intents_UPDATE\n             AFTER UPDATE ON merge_intents BEGIN\n             INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'merge_intents');\n             END"]
["trigger","board_changes_metadata_DELETE","metadata","CREATE TRIGGER board_changes_metadata_DELETE AFTER DELETE ON metadata WHEN OLD.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END"]
["trigger","board_changes_metadata_INSERT","metadata","CREATE TRIGGER board_changes_metadata_INSERT AFTER INSERT ON metadata WHEN NEW.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END"]
["trigger","board_changes_metadata_UPDATE","metadata","CREATE TRIGGER board_changes_metadata_UPDATE AFTER UPDATE ON metadata WHEN OLD.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') OR NEW.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END"]
["trigger","board_changes_operator_questions_DELETE","operator_questions","CREATE TRIGGER board_changes_operator_questions_DELETE AFTER DELETE ON operator_questions BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'operator_questions' WHERE OLD.work_item_id IS NOT NULL; END"]
["trigger","board_changes_operator_questions_INSERT","operator_questions","CREATE TRIGGER board_changes_operator_questions_INSERT AFTER INSERT ON operator_questions BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'operator_questions' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_operator_questions_UPDATE","operator_questions","CREATE TRIGGER board_changes_operator_questions_UPDATE AFTER UPDATE ON operator_questions BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'operator_questions' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'operator_questions' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_planner_runs_DELETE","planner_runs","CREATE TRIGGER board_changes_planner_runs_DELETE AFTER DELETE ON planner_runs BEGIN INSERT INTO board_changes(source) VALUES ('planner_runs'); END"]
["trigger","board_changes_planner_runs_INSERT","planner_runs","CREATE TRIGGER board_changes_planner_runs_INSERT AFTER INSERT ON planner_runs BEGIN INSERT INTO board_changes(source) VALUES ('planner_runs'); END"]
["trigger","board_changes_planner_runs_UPDATE","planner_runs","CREATE TRIGGER board_changes_planner_runs_UPDATE AFTER UPDATE ON planner_runs BEGIN INSERT INTO board_changes(source) VALUES ('planner_runs'); END"]
["trigger","board_changes_pr_merge_evidence_DELETE","pr_merge_evidence","CREATE TRIGGER board_changes_pr_merge_evidence_DELETE\n             AFTER DELETE ON pr_merge_evidence BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT root_task_id, 'pr_merge_evidence'\n             FROM (WITH affected(root_task_id) AS (SELECT OLD.root_task_id) SELECT root_task_id FROM affected);\n             END"]
["trigger","board_changes_pr_merge_evidence_INSERT","pr_merge_evidence","CREATE TRIGGER board_changes_pr_merge_evidence_INSERT\n             AFTER INSERT ON pr_merge_evidence BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT root_task_id, 'pr_merge_evidence'\n             FROM (WITH affected(root_task_id) AS (SELECT NEW.root_task_id) SELECT root_task_id FROM affected);\n             END"]
["trigger","board_changes_pr_merge_evidence_UPDATE","pr_merge_evidence","CREATE TRIGGER board_changes_pr_merge_evidence_UPDATE\n             AFTER UPDATE ON pr_merge_evidence BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT root_task_id, 'pr_merge_evidence'\n             FROM (WITH affected(root_task_id) AS (SELECT OLD.root_task_id UNION SELECT NEW.root_task_id) SELECT root_task_id FROM affected);\n             END"]
["trigger","board_changes_pr_review_batch_members_DELETE","pr_review_batch_members","CREATE TRIGGER board_changes_pr_review_batch_members_DELETE AFTER DELETE ON pr_review_batch_members BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_batch_members' FROM (WITH affected(value) AS (SELECT work_item_id FROM work_executions WHERE id = OLD.execution_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_batch_members_INSERT","pr_review_batch_members","CREATE TRIGGER board_changes_pr_review_batch_members_INSERT AFTER INSERT ON pr_review_batch_members BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_batch_members' FROM (WITH affected(value) AS (SELECT work_item_id FROM work_executions WHERE id = NEW.execution_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_batch_members_UPDATE","pr_review_batch_members","CREATE TRIGGER board_changes_pr_review_batch_members_UPDATE AFTER UPDATE OF execution_id, role ON pr_review_batch_members BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_batch_members' FROM (WITH affected(value) AS (SELECT work_item_id FROM work_executions WHERE id = OLD.execution_id UNION SELECT work_item_id FROM work_executions WHERE id = NEW.execution_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_batches_DELETE","pr_review_batches","CREATE TRIGGER board_changes_pr_review_batches_DELETE AFTER DELETE ON pr_review_batches BEGIN INSERT INTO board_changes(source) VALUES ('pr_review_batches'); END"]
["trigger","board_changes_pr_review_batches_INSERT","pr_review_batches","CREATE TRIGGER board_changes_pr_review_batches_INSERT AFTER INSERT ON pr_review_batches BEGIN INSERT INTO board_changes(source) VALUES ('pr_review_batches'); END"]
["trigger","board_changes_pr_review_batches_UPDATE","pr_review_batches","CREATE TRIGGER board_changes_pr_review_batches_UPDATE AFTER UPDATE ON pr_review_batches BEGIN INSERT INTO board_changes(source) VALUES ('pr_review_batches'); END"]
["trigger","board_changes_pr_review_guide_attempts_DELETE","pr_review_guide_attempts","CREATE TRIGGER board_changes_pr_review_guide_attempts_DELETE AFTER DELETE ON pr_review_guide_attempts BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_attempts' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_attempts_INSERT","pr_review_guide_attempts","CREATE TRIGGER board_changes_pr_review_guide_attempts_INSERT AFTER INSERT ON pr_review_guide_attempts BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_attempts' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_attempts_UPDATE","pr_review_guide_attempts","CREATE TRIGGER board_changes_pr_review_guide_attempts_UPDATE AFTER UPDATE OF id, series_id, status, error, finished_at, request_epoch, comparison_id, prompt_version ON pr_review_guide_attempts BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_attempts' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id UNION SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_revision_heads_DELETE","pr_review_guide_revision_heads","CREATE TRIGGER board_changes_pr_review_guide_revision_heads_DELETE AFTER DELETE ON pr_review_guide_revision_heads BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_revision_heads' FROM (WITH affected(value) AS (SELECT OLD.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_revision_heads_INSERT","pr_review_guide_revision_heads","CREATE TRIGGER board_changes_pr_review_guide_revision_heads_INSERT AFTER INSERT ON pr_review_guide_revision_heads BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_revision_heads' FROM (WITH affected(value) AS (SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_revision_heads_UPDATE","pr_review_guide_revision_heads","CREATE TRIGGER board_changes_pr_review_guide_revision_heads_UPDATE AFTER UPDATE OF root_task_id, revision_task_id, observation_sequence, head_sha, pr_url ON pr_review_guide_revision_heads BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_revision_heads' FROM (WITH affected(value) AS (SELECT OLD.root_task_id UNION SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_source_comparisons_DELETE","pr_review_guide_source_comparisons","CREATE TRIGGER board_changes_pr_review_guide_source_comparisons_DELETE AFTER DELETE ON pr_review_guide_source_comparisons BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_comparisons' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_source_comparisons_INSERT","pr_review_guide_source_comparisons","CREATE TRIGGER board_changes_pr_review_guide_source_comparisons_INSERT AFTER INSERT ON pr_review_guide_source_comparisons BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_comparisons' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_source_comparisons_UPDATE","pr_review_guide_source_comparisons","CREATE TRIGGER board_changes_pr_review_guide_source_comparisons_UPDATE AFTER UPDATE OF id, series_id, head_sha ON pr_review_guide_source_comparisons BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_comparisons' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id UNION SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_source_series_DELETE","pr_review_guide_source_series","CREATE TRIGGER board_changes_pr_review_guide_source_series_DELETE AFTER DELETE ON pr_review_guide_source_series BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_series' FROM (WITH affected(value) AS (SELECT OLD.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_source_series_INSERT","pr_review_guide_source_series","CREATE TRIGGER board_changes_pr_review_guide_source_series_INSERT AFTER INSERT ON pr_review_guide_source_series BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_series' FROM (WITH affected(value) AS (SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_source_series_UPDATE","pr_review_guide_source_series","CREATE TRIGGER board_changes_pr_review_guide_source_series_UPDATE AFTER UPDATE OF id, root_task_id, canonical_pr_url, guide_lifecycle, readable_version_id, selected_comparison_id, latest_observation_sequence, last_capture_error, request_epoch ON pr_review_guide_source_series BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_series' FROM (WITH affected(value) AS (SELECT OLD.root_task_id UNION SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_updates_DELETE","pr_review_guide_updates","CREATE TRIGGER board_changes_pr_review_guide_updates_DELETE AFTER DELETE ON pr_review_guide_updates BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_updates' FROM (WITH affected(value) AS (SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = OLD.attempt_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_updates_INSERT","pr_review_guide_updates","CREATE TRIGGER board_changes_pr_review_guide_updates_INSERT AFTER INSERT ON pr_review_guide_updates BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_updates' FROM (WITH affected(value) AS (SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = NEW.attempt_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_updates_UPDATE","pr_review_guide_updates","CREATE TRIGGER board_changes_pr_review_guide_updates_UPDATE AFTER UPDATE OF attempt_id ON pr_review_guide_updates BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_updates' FROM (WITH affected(value) AS (SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = OLD.attempt_id UNION SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = NEW.attempt_id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_versions_DELETE","pr_review_guide_versions","CREATE TRIGGER board_changes_pr_review_guide_versions_DELETE AFTER DELETE ON pr_review_guide_versions BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_versions' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = OLD.id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_versions_INSERT","pr_review_guide_versions","CREATE TRIGGER board_changes_pr_review_guide_versions_INSERT AFTER INSERT ON pr_review_guide_versions BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_versions' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = NEW.id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_guide_versions_UPDATE","pr_review_guide_versions","CREATE TRIGGER board_changes_pr_review_guide_versions_UPDATE AFTER UPDATE OF id, comparison_id ON pr_review_guide_versions BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_versions' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = OLD.id UNION SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = NEW.id) SELECT value FROM affected) WHERE value IS NOT NULL; END"]
["trigger","board_changes_pr_review_verdicts_DELETE","pr_review_verdicts","CREATE TRIGGER board_changes_pr_review_verdicts_DELETE AFTER DELETE ON pr_review_verdicts BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'pr_review_verdicts' WHERE OLD.work_item_id IS NOT NULL; END"]
["trigger","board_changes_pr_review_verdicts_INSERT","pr_review_verdicts","CREATE TRIGGER board_changes_pr_review_verdicts_INSERT AFTER INSERT ON pr_review_verdicts BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'pr_review_verdicts' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_pr_review_verdicts_UPDATE","pr_review_verdicts","CREATE TRIGGER board_changes_pr_review_verdicts_UPDATE AFTER UPDATE ON pr_review_verdicts BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'pr_review_verdicts' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'pr_review_verdicts' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_products_DELETE","products","CREATE TRIGGER board_changes_products_DELETE AFTER DELETE ON products BEGIN INSERT INTO board_changes(source) VALUES ('products'); END"]
["trigger","board_changes_products_INSERT","products","CREATE TRIGGER board_changes_products_INSERT AFTER INSERT ON products BEGIN INSERT INTO board_changes(source) VALUES ('products'); END"]
["trigger","board_changes_products_UPDATE","products","CREATE TRIGGER board_changes_products_UPDATE AFTER UPDATE ON products BEGIN INSERT INTO board_changes(source) VALUES ('products'); END"]
["trigger","board_changes_project_plan_proposals_DELETE","project_plan_proposals","CREATE TRIGGER board_changes_project_plan_proposals_DELETE\n             AFTER DELETE ON project_plan_proposals BEGIN\n                 INSERT INTO board_changes(item_id, source)\n                 SELECT OLD.design_task_id, 'project_plan_proposals'\n                 WHERE OLD.design_task_id IS NOT NULL;\n             END"]
["trigger","board_changes_project_plan_proposals_INSERT","project_plan_proposals","CREATE TRIGGER board_changes_project_plan_proposals_INSERT\n             AFTER INSERT ON project_plan_proposals BEGIN\n                 INSERT INTO board_changes(item_id, source)\n                 SELECT NEW.design_task_id, 'project_plan_proposals'\n                 WHERE NEW.design_task_id IS NOT NULL;\n             END"]
["trigger","board_changes_project_plan_proposals_UPDATE","project_plan_proposals","CREATE TRIGGER board_changes_project_plan_proposals_UPDATE\n             AFTER UPDATE ON project_plan_proposals BEGIN\n                 INSERT INTO board_changes(item_id, source)\n                 SELECT value, 'project_plan_proposals' FROM (\n                     WITH affected(value) AS (\n                         SELECT OLD.design_task_id UNION SELECT NEW.design_task_id\n                     ) SELECT value FROM affected\n                 ) WHERE value IS NOT NULL;\n             END"]
["trigger","board_changes_projects_DELETE","projects","CREATE TRIGGER board_changes_projects_DELETE AFTER DELETE ON projects BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END"]
["trigger","board_changes_projects_INSERT","projects","CREATE TRIGGER board_changes_projects_INSERT AFTER INSERT ON projects BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END"]
["trigger","board_changes_projects_UPDATE","projects","CREATE TRIGGER board_changes_projects_UPDATE AFTER UPDATE ON projects BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END"]
["trigger","board_changes_tasks_DELETE","tasks","CREATE TRIGGER board_changes_tasks_DELETE AFTER DELETE ON tasks BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.id, 'tasks' WHERE OLD.id IS NOT NULL;INSERT INTO board_changes(item_id, source) SELECT OLD.parent_task_id, 'tasks' WHERE OLD.parent_task_id IS NOT NULL; END"]
["trigger","board_changes_tasks_INSERT","tasks","CREATE TRIGGER board_changes_tasks_INSERT AFTER INSERT ON tasks BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.id, 'tasks' WHERE NEW.id IS NOT NULL;INSERT INTO board_changes(item_id, source) SELECT NEW.parent_task_id, 'tasks' WHERE NEW.parent_task_id IS NOT NULL; END"]
["trigger","board_changes_tasks_UPDATE","tasks","CREATE TRIGGER board_changes_tasks_UPDATE AFTER UPDATE ON tasks BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.id, 'tasks' WHERE OLD.id IS NOT NULL AND OLD.id IS NOT NEW.id;INSERT INTO board_changes(item_id, source) SELECT OLD.parent_task_id, 'tasks' WHERE OLD.parent_task_id IS NOT NULL AND OLD.parent_task_id IS NOT NEW.parent_task_id;INSERT INTO board_changes(item_id, source) SELECT NEW.id, 'tasks' WHERE NEW.id IS NOT NULL;INSERT INTO board_changes(item_id, source) SELECT NEW.parent_task_id, 'tasks' WHERE NEW.parent_task_id IS NOT NULL; END"]
["trigger","board_changes_trunk_merge_intents_DELETE","trunk_merge_intents","CREATE TRIGGER board_changes_trunk_merge_intents_DELETE\n             AFTER DELETE ON trunk_merge_intents BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT OLD.work_item_id, 'trunk_merge_intents' WHERE OLD.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_trunk_merge_intents_INSERT","trunk_merge_intents","CREATE TRIGGER board_changes_trunk_merge_intents_INSERT\n             AFTER INSERT ON trunk_merge_intents BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT NEW.work_item_id, 'trunk_merge_intents' WHERE NEW.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_trunk_merge_intents_UPDATE","trunk_merge_intents","CREATE TRIGGER board_changes_trunk_merge_intents_UPDATE\n             AFTER UPDATE OF work_item_id, pr_url, status, last_trunk_state ON trunk_merge_intents BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT value, 'trunk_merge_intents' FROM (\n               WITH affected(value) AS (\n                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id\n               ) SELECT value FROM affected\n             ) WHERE value IS NOT NULL;\n             END"]
["trigger","board_changes_work_attachments_DELETE","work_attachments","CREATE TRIGGER board_changes_work_attachments_DELETE AFTER DELETE ON work_attachments BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'work_attachments' WHERE OLD.work_item_id IS NOT NULL; END"]
["trigger","board_changes_work_attachments_INSERT","work_attachments","CREATE TRIGGER board_changes_work_attachments_INSERT AFTER INSERT ON work_attachments BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'work_attachments' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_work_attachments_UPDATE","work_attachments","CREATE TRIGGER board_changes_work_attachments_UPDATE AFTER UPDATE ON work_attachments BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'work_attachments' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'work_attachments' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_work_attention_items_DELETE","work_attention_items","CREATE TRIGGER board_changes_work_attention_items_DELETE AFTER DELETE ON work_attention_items BEGIN INSERT INTO board_changes(source) VALUES ('work_attention_items'); END"]
["trigger","board_changes_work_attention_items_INSERT","work_attention_items","CREATE TRIGGER board_changes_work_attention_items_INSERT AFTER INSERT ON work_attention_items BEGIN INSERT INTO board_changes(source) VALUES ('work_attention_items'); END"]
["trigger","board_changes_work_attention_items_UPDATE","work_attention_items","CREATE TRIGGER board_changes_work_attention_items_UPDATE AFTER UPDATE ON work_attention_items BEGIN INSERT INTO board_changes(source) VALUES ('work_attention_items'); END"]
["trigger","board_changes_work_item_creation_provenance_DELETE","work_item_creation_provenance","CREATE TRIGGER board_changes_work_item_creation_provenance_DELETE\n             AFTER DELETE ON work_item_creation_provenance BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT OLD.work_item_id, 'work_item_creation_provenance' WHERE OLD.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_work_item_creation_provenance_INSERT","work_item_creation_provenance","CREATE TRIGGER board_changes_work_item_creation_provenance_INSERT\n             AFTER INSERT ON work_item_creation_provenance BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT NEW.work_item_id, 'work_item_creation_provenance' WHERE NEW.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_work_item_creation_provenance_UPDATE","work_item_creation_provenance","CREATE TRIGGER board_changes_work_item_creation_provenance_UPDATE\n             AFTER UPDATE ON work_item_creation_provenance BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT value, 'work_item_creation_provenance' FROM (\n               WITH affected(value) AS (\n                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id\n               ) SELECT value FROM affected\n             ) WHERE value IS NOT NULL;\n             END"]
["trigger","board_changes_work_item_dependencies_DELETE","work_item_dependencies","CREATE TRIGGER board_changes_work_item_dependencies_DELETE AFTER DELETE ON work_item_dependencies BEGIN INSERT INTO board_changes(source) VALUES ('work_item_dependencies'); END"]
["trigger","board_changes_work_item_dependencies_INSERT","work_item_dependencies","CREATE TRIGGER board_changes_work_item_dependencies_INSERT AFTER INSERT ON work_item_dependencies BEGIN INSERT INTO board_changes(source) VALUES ('work_item_dependencies'); END"]
["trigger","board_changes_work_item_dependencies_UPDATE","work_item_dependencies","CREATE TRIGGER board_changes_work_item_dependencies_UPDATE AFTER UPDATE ON work_item_dependencies BEGIN INSERT INTO board_changes(source) VALUES ('work_item_dependencies'); END"]
["trigger","board_changes_work_item_file_count_allowances_DELETE","work_item_file_count_allowances","CREATE TRIGGER board_changes_work_item_file_count_allowances_DELETE\n             AFTER DELETE ON work_item_file_count_allowances BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT OLD.work_item_id, 'work_item_file_count_allowances' WHERE OLD.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_work_item_file_count_allowances_INSERT","work_item_file_count_allowances","CREATE TRIGGER board_changes_work_item_file_count_allowances_INSERT\n             AFTER INSERT ON work_item_file_count_allowances BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT NEW.work_item_id, 'work_item_file_count_allowances' WHERE NEW.work_item_id IS NOT NULL;\n             END"]
["trigger","board_changes_work_item_file_count_allowances_UPDATE","work_item_file_count_allowances","CREATE TRIGGER board_changes_work_item_file_count_allowances_UPDATE\n             AFTER UPDATE OF work_item_id, files, file_limit, execution_id, recorded_at ON work_item_file_count_allowances BEGIN\n             INSERT INTO board_changes(item_id, source)\n             SELECT value, 'work_item_file_count_allowances' FROM (\n               WITH affected(value) AS (\n                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id\n               ) SELECT value FROM affected\n             ) WHERE value IS NOT NULL;\n             END"]
["trigger","board_changes_worker_proposals_DELETE","worker_proposals","CREATE TRIGGER board_changes_worker_proposals_DELETE AFTER DELETE ON worker_proposals BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'worker_proposals' WHERE OLD.work_item_id IS NOT NULL; END"]
["trigger","board_changes_worker_proposals_INSERT","worker_proposals","CREATE TRIGGER board_changes_worker_proposals_INSERT AFTER INSERT ON worker_proposals BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'worker_proposals' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_changes_worker_proposals_UPDATE","worker_proposals","CREATE TRIGGER board_changes_worker_proposals_UPDATE AFTER UPDATE ON worker_proposals BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'worker_proposals' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'worker_proposals' WHERE NEW.work_item_id IS NOT NULL; END"]
["trigger","board_review_epoch_execution_delete","work_executions","CREATE TRIGGER board_review_epoch_execution_delete\n     AFTER DELETE ON work_executions\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_execution_insert","work_executions","CREATE TRIGGER board_review_epoch_execution_insert\n     AFTER INSERT ON work_executions\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_execution_update","work_executions","CREATE TRIGGER board_review_epoch_execution_update\n     AFTER UPDATE OF work_item_id, kind, status, finished_at, pr_head_after ON work_executions\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT OLD.work_item_id, 1 WHERE OLD.work_item_id IS NOT NEW.work_item_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks\n         WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_proposal_delete","worker_proposals","CREATE TRIGGER board_review_epoch_proposal_delete\n     AFTER DELETE ON worker_proposals\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT OLD.work_item_id, 1 WHERE OLD.work_item_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT v.work_item_id, 1 FROM pr_review_verdicts v WHERE v.proposal_id = OLD.id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT t.parent_task_id, 1 FROM pr_review_verdicts v JOIN tasks t ON t.id = v.work_item_id\n         WHERE v.proposal_id = OLD.id AND t.parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_proposal_insert","worker_proposals","CREATE TRIGGER board_review_epoch_proposal_insert\n     AFTER INSERT ON worker_proposals\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT NEW.work_item_id, 1 WHERE NEW.work_item_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_proposal_update","worker_proposals","CREATE TRIGGER board_review_epoch_proposal_update\n     AFTER UPDATE OF work_item_id, kind, state, payload_json ON worker_proposals\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT NEW.work_item_id, 1 WHERE NEW.work_item_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT OLD.work_item_id, 1\n         WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT v.work_item_id, 1 FROM pr_review_verdicts v WHERE v.proposal_id = NEW.id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT t.parent_task_id, 1 FROM pr_review_verdicts v JOIN tasks t ON t.id = v.work_item_id\n         WHERE v.proposal_id = NEW.id AND t.parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_task_delete","tasks","CREATE TRIGGER board_review_epoch_task_delete\n     AFTER DELETE ON tasks\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT OLD.parent_task_id, 1 WHERE OLD.parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_task_insert","tasks","CREATE TRIGGER board_review_epoch_task_insert\n     AFTER INSERT ON tasks\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT NEW.parent_task_id, 1 WHERE NEW.parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_task_update","tasks","CREATE TRIGGER board_review_epoch_task_update\n     AFTER UPDATE OF kind, status, deleted_at, parent_task_id, pr_url, pr_head_sha,\n                     ci_required_state, pr_mergeable_state, last_reviewed_sha, name, description\n     ON tasks\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT NEW.parent_task_id, 1 WHERE NEW.parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT OLD.parent_task_id, 1\n         WHERE OLD.parent_task_id IS NOT NULL AND OLD.parent_task_id IS NOT NEW.parent_task_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_verdict_delete","pr_review_verdicts","CREATE TRIGGER board_review_epoch_verdict_delete\n     AFTER DELETE ON pr_review_verdicts\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_verdict_insert","pr_review_verdicts","CREATE TRIGGER board_review_epoch_verdict_insert\n     AFTER INSERT ON pr_review_verdicts\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_review_epoch_verdict_update","pr_review_verdicts","CREATE TRIGGER board_review_epoch_verdict_update\n     AFTER UPDATE ON pr_review_verdicts\n     BEGIN\n         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT OLD.work_item_id, 1 WHERE OLD.work_item_id IS NOT NEW.work_item_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_review_epoch(work_item_id, epoch)\n         SELECT parent_task_id, 1 FROM tasks\n         WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_execution_delete","work_executions","CREATE TRIGGER board_runtime_epoch_execution_delete\n     AFTER DELETE ON work_executions\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_execution_insert","work_executions","CREATE TRIGGER board_runtime_epoch_execution_insert\n     AFTER INSERT ON work_executions\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_execution_reassigned","work_executions","CREATE TRIGGER board_runtime_epoch_execution_reassigned\n     AFTER UPDATE OF work_item_id ON work_executions\n     WHEN OLD.work_item_id IS NOT NEW.work_item_id\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_execution_update","work_executions","CREATE TRIGGER board_runtime_epoch_execution_update\n     AFTER UPDATE ON work_executions\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_run_delete","work_runs","CREATE TRIGGER board_runtime_epoch_run_delete\n     AFTER DELETE ON work_runs\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch)\n         SELECT work_item_id, 1 FROM work_executions WHERE id = OLD.execution_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_run_finished","work_runs","CREATE TRIGGER board_runtime_epoch_run_finished\n         AFTER UPDATE OF finished_at ON work_runs\n         WHEN OLD.finished_at IS NOT NEW.finished_at\n         BEGIN\n             INSERT INTO board_runtime_epoch(work_item_id, epoch)\n             SELECT work_item_id, 1 FROM work_executions WHERE id = NEW.execution_id\n             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         END"]
["trigger","board_runtime_epoch_run_insert","work_runs","CREATE TRIGGER board_runtime_epoch_run_insert\n     AFTER INSERT ON work_runs\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch)\n         SELECT work_item_id, 1 FROM work_executions WHERE id = NEW.execution_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","board_runtime_epoch_run_update","work_runs","CREATE TRIGGER board_runtime_epoch_run_update\n     AFTER UPDATE OF status, execution_id, created_at ON work_runs\n     BEGIN\n         INSERT INTO board_runtime_epoch(work_item_id, epoch)\n         SELECT work_item_id, 1 FROM work_executions WHERE id = NEW.execution_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n         INSERT INTO board_runtime_epoch(work_item_id, epoch)\n         SELECT work_item_id, 1 FROM work_executions\n         WHERE id = OLD.execution_id AND OLD.execution_id IS NOT NEW.execution_id\n         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;\n     END"]
["trigger","candidate_origin_deleted","tasks","CREATE TRIGGER candidate_origin_deleted\n         AFTER UPDATE OF deleted_at ON tasks\n         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL BEGIN\n             UPDATE candidate_tasks SET closure_reason = 'origins_deleted', updated_at = NEW.updated_at\n             WHERE state IN ('unreviewed', 'kept') AND closure_reason IS NULL\n             AND id IN (SELECT candidate_id FROM candidate_origins WHERE work_item_id = NEW.id)\n             AND NOT EXISTS (\n                 SELECT 1 FROM candidate_origins o JOIN tasks t ON t.id = o.work_item_id\n                 WHERE o.candidate_id = candidate_tasks.id AND t.deleted_at IS NULL\n             );\n         END"]
["trigger","candidate_product_archived","products","CREATE TRIGGER candidate_product_archived\n         AFTER UPDATE OF status ON products WHEN NEW.status = 'archived' BEGIN\n             UPDATE candidate_tasks SET closure_reason = 'product_archived', updated_at = NEW.updated_at\n             WHERE product_id = NEW.id AND state IN ('unreviewed', 'kept') AND closure_reason IS NULL;\n         END"]
["trigger","candidate_raise_origin_deleted","tasks","CREATE TRIGGER candidate_raise_origin_deleted\n         AFTER UPDATE OF deleted_at ON tasks\n         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL\n         BEGIN\n             UPDATE operator_questions\n             SET work_item_id = (\n                 SELECT t.id\n                 FROM candidate_reviews r\n                 JOIN candidate_origins o ON o.candidate_id = r.candidate_id\n                 JOIN tasks t ON t.id = o.work_item_id\n                 WHERE r.event_id = operator_questions.gatekeeper_event_id\n                   AND t.deleted_at IS NULL\n                   AND t.id != NEW.id\n                   AND NOT EXISTS (\n                       SELECT 1 FROM operator_questions other\n                       WHERE other.work_item_id = t.id\n                         AND other.status = 'open'\n                         AND COALESCE(other.question_kind, 'worker') = 'candidate_review'\n                   )\n                 ORDER BY o.created_at, o.source_key\n                 LIMIT 1\n             )\n             WHERE work_item_id = NEW.id\n               AND status IN ('open', 'pending_gatekeeper')\n               AND COALESCE(question_kind, 'worker') = 'candidate_review'\n               AND EXISTS (\n                   SELECT 1\n                   FROM candidate_reviews r\n                   JOIN candidate_origins o ON o.candidate_id = r.candidate_id\n                   JOIN tasks t ON t.id = o.work_item_id\n                   WHERE r.event_id = operator_questions.gatekeeper_event_id\n                     AND t.deleted_at IS NULL\n                     AND t.id != NEW.id\n                     AND NOT EXISTS (\n                         SELECT 1 FROM operator_questions other\n                         WHERE other.work_item_id = t.id\n                           AND other.status = 'open'\n                           AND COALESCE(other.question_kind, 'worker') = 'candidate_review'\n                     )\n               );\n             UPDATE candidate_reviews\n             SET verdict = NULL, reason = NULL, decided_at = NULL, owner_decision = NULL\n             WHERE verdict = 'RAISE'\n               AND owner_decision IS NULL\n               AND event_id IN (\n                   SELECT q.gatekeeper_event_id FROM operator_questions q\n                   WHERE q.work_item_id = NEW.id\n                     AND COALESCE(q.question_kind, 'worker') = 'candidate_review'\n                     AND q.status IN ('open', 'pending_gatekeeper')\n                     AND q.gatekeeper_event_id IS NOT NULL\n               );\n             UPDATE operator_questions\n             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'\n             WHERE work_item_id = NEW.id\n               AND status IN ('open', 'pending_gatekeeper')\n               AND COALESCE(question_kind, 'worker') = 'candidate_review';\n         END"]
["trigger","conflict_deferral_board_insert","conflict_resolutions","CREATE TRIGGER conflict_deferral_board_insert\n            AFTER INSERT ON conflict_resolutions WHEN NEW.status = 'deferred'\n         BEGIN\n            INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'conflict_resolutions');\n         END"]
["trigger","conflict_deferral_board_update","conflict_resolutions","CREATE TRIGGER conflict_deferral_board_update\n            AFTER UPDATE OF status ON conflict_resolutions\n            WHEN OLD.status = 'deferred' AND NEW.status IS NOT OLD.status\n         BEGIN\n            INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'conflict_resolutions');\n         END"]
["trigger","deferred_scope_execution_hold","work_executions","CREATE TRIGGER deferred_scope_execution_hold BEFORE INSERT ON work_executions\n          WHEN EXISTS (SELECT 1 FROM deferred_scope_reviews r WHERE r.task_id = NEW.work_item_id\n            AND (r.verdict IS NULL OR r.verdict = 'REJECT'\n              OR (r.verdict = 'RAISE' AND (r.owner_decision IS NULL OR r.owner_decision = 'NO'))))\n         BEGIN SELECT RAISE(ABORT, 'Deferred scope has not been released for execution'); END"]
["trigger","deferred_scope_task_hold","tasks","CREATE TRIGGER deferred_scope_task_hold BEFORE UPDATE OF autostart, status ON tasks\n          WHEN (NEW.autostart = 1 OR NEW.status = 'active')\n            AND EXISTS (SELECT 1 FROM deferred_scope_reviews r WHERE r.task_id = NEW.id\n              AND (r.verdict IS NULL OR r.verdict = 'REJECT'\n                OR (r.verdict = 'RAISE' AND (r.owner_decision IS NULL OR r.owner_decision = 'NO'))))\n          BEGIN SELECT RAISE(ABORT, 'Deferred scope requires a coordinator verdict and any owner answer before starting'); END"]
["trigger","execution_state_transitions_insert","work_executions","CREATE TRIGGER execution_state_transitions_insert AFTER INSERT ON work_executions\n         BEGIN\n            INSERT INTO execution_state_transitions (execution_id, changed_at)\n                VALUES (NEW.id, CAST(strftime('%s','now') AS INTEGER))\n                ON CONFLICT(execution_id) DO UPDATE SET changed_at = excluded.changed_at, age_is_lower_bound = 0;\n         END"]
["trigger","execution_state_transitions_update","work_executions","CREATE TRIGGER execution_state_transitions_update\n         AFTER UPDATE OF status, dispatch_wait_reason ON work_executions\n         WHEN OLD.status IS NOT NEW.status OR OLD.dispatch_wait_reason IS NOT NEW.dispatch_wait_reason\n         BEGIN\n            INSERT INTO execution_state_transitions (execution_id, changed_at)\n                VALUES (NEW.id, CAST(strftime('%s','now') AS INTEGER))\n                ON CONFLICT(execution_id) DO UPDATE SET changed_at = excluded.changed_at, age_is_lower_bound = 0;\n         END"]
["trigger","execution_wait_history_insert","work_executions","CREATE TRIGGER execution_wait_history_insert AFTER INSERT ON work_executions\n         WHEN NEW.status = 'waiting_human' BEGIN\n            INSERT INTO execution_wait_history (execution_id, changed_at)\n                VALUES (NEW.id, strftime('%s','now'));\n         END"]
["trigger","execution_wait_history_update","work_executions","CREATE TRIGGER execution_wait_history_update AFTER UPDATE OF status ON work_executions\n         WHEN NEW.status = 'waiting_human' AND OLD.status IS NOT NEW.status BEGIN\n            INSERT INTO execution_wait_history (execution_id, changed_at)\n                VALUES (NEW.id, strftime('%s','now'));\n         END"]
["trigger","gatekeeper_events_task_override","tasks","CREATE TRIGGER gatekeeper_events_task_override\n         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks\n         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)\n           AND (NEW.deleted_at IS NOT OLD.deleted_at\n             OR NEW.status IS NOT OLD.status\n             OR NEW.blocked_reason IS NOT OLD.blocked_reason)\n         BEGIN\n             UPDATE gatekeeper_events\n             SET state = 'resolved',\n                 disposition = 'superseded_by_operator',\n                 resolved_at = strftime('%s', 'now')\n             WHERE work_item_id = NEW.id\n               AND state IN ('queued', 'evaluating')\n               AND trigger_kind != 'unparkable_question'\n               AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')\n               AND (NEW.deleted_at IS NOT NULL\n                 OR (1\n                   AND COALESCE((SELECT actor FROM task_status_audit_context), 'engine') != 'engine'))\n               AND (NEW.deleted_at IS NOT NULL\n                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')\n                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason\n                     AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));\n         END"]
["trigger","gatekeeper_operator_dep_delete","work_item_dependencies","CREATE TRIGGER gatekeeper_operator_dep_delete\n         AFTER DELETE ON work_item_dependencies\n         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)\n           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))\n         BEGIN\n           UPDATE gatekeeper_events\n           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')\n           WHERE state IN ('queued', 'evaluating')\n             AND (\n               work_item_id IN (OLD.dependent_id, OLD.prerequisite_id)\n               OR id IN (\n                 SELECT gatekeeper_event_id FROM gatekeeper_actions\n                 WHERE target_id IN (OLD.dependent_id, OLD.prerequisite_id)\n               )\n             );\n         END"]
["trigger","gatekeeper_operator_dep_insert","work_item_dependencies","CREATE TRIGGER gatekeeper_operator_dep_insert\n         AFTER INSERT ON work_item_dependencies\n         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)\n           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))\n         BEGIN\n           UPDATE gatekeeper_events\n           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')\n           WHERE state IN ('queued', 'evaluating')\n             AND (\n               work_item_id IN (NEW.dependent_id, NEW.prerequisite_id)\n               OR id IN (\n                 SELECT gatekeeper_event_id FROM gatekeeper_actions\n                 WHERE target_id IN (NEW.dependent_id, NEW.prerequisite_id)\n               )\n             )\n             AND NOT EXISTS (\n               SELECT 1 FROM operator_questions q\n               WHERE q.id = gatekeeper_events.operator_question_id\n                 AND q.work_item_id = NEW.dependent_id\n                 AND q.status = 'pending_gatekeeper' AND NEW.relation = 'blocks'\n                 AND json_extract(q.question_json, '$.answer_type.kind') = 'link_prerequisite_task'\n                 AND json_extract(q.question_json, '$.answer_type.work_item_id') = NEW.prerequisite_id\n             );\n         END"]
["trigger","gatekeeper_operator_edit","tasks","CREATE TRIGGER gatekeeper_operator_edit\n         AFTER UPDATE ON tasks\n         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)\n           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))\n         BEGIN\n           INSERT OR IGNORE INTO gatekeeper_event_operator_edits (gatekeeper_event_id, work_item_id)\n           SELECT id, NEW.id FROM gatekeeper_events WHERE state IN ('queued', 'evaluating');\n           UPDATE gatekeeper_events\n           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')\n           WHERE state IN ('queued', 'evaluating')\n             AND (1)\n             AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')\n             AND (\n               work_item_id = NEW.id\n               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.id)\n             );\n         END"]
["trigger","gatekeeper_operator_question_edit","operator_questions","CREATE TRIGGER gatekeeper_operator_question_edit\n         AFTER UPDATE OF status ON operator_questions\n         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)\n           AND OLD.status IS NOT NEW.status\n           AND (\n             NEW.answered_by IN ('human', 'boss')\n             OR (NEW.status = 'withdrawn' AND NEW.withdrawn_reason = 'dismissed')\n             OR EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))\n           )\n         BEGIN\n           UPDATE gatekeeper_events\n           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')\n           WHERE state IN ('queued', 'evaluating')\n             AND (\n               work_item_id = NEW.work_item_id\n               OR (NEW.gatekeeper_event_id IS NOT NULL AND id = NEW.gatekeeper_event_id)\n               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.work_item_id)\n             );\n         END"]
["trigger","gatekeeper_question_withdrawn","operator_questions","CREATE TRIGGER gatekeeper_question_withdrawn\n         AFTER UPDATE OF status, gatekeeper_event_id ON operator_questions\n         WHEN NEW.status = 'withdrawn'\n           AND NEW.withdrawn_reason IS NOT 'gatekeeper_replaced'\n           AND NEW.withdrawn_reason IS NOT 'dismissed'\n         BEGIN\n           UPDATE gatekeeper_events\n           SET state = 'resolved', disposition = 'question_withdrawn',\n               decision_summary = 'question withdrawn: ' || COALESCE(NEW.withdrawn_reason, 'unknown reason'),\n               resolved_at = strftime('%s', 'now')\n           WHERE operator_question_id = NEW.id\n             AND state IN ('queued', 'evaluating');\n         END"]
["trigger","gatekeeper_superseded_pending_question","gatekeeper_events","CREATE TRIGGER gatekeeper_superseded_pending_question\n         AFTER UPDATE OF disposition ON gatekeeper_events\n         WHEN NEW.disposition = 'superseded_by_operator' AND OLD.disposition IS NOT NEW.disposition\n         BEGIN\n           UPDATE operator_questions SET status = 'open'\n           WHERE gatekeeper_event_id = NEW.id AND status = 'pending_gatekeeper'\n             AND EXISTS (SELECT 1 FROM tasks WHERE id = NEW.work_item_id AND status = 'blocked'\n                         AND blocked_reason = 'awaiting_gatekeeper' AND deleted_at IS NULL);\n           UPDATE tasks SET blocked_reason = CASE\n             WHEN EXISTS (SELECT 1 FROM operator_questions WHERE gatekeeper_event_id = NEW.id AND status = 'open')\n             THEN 'awaiting_operator_answer' ELSE 'worker_failed' END\n           WHERE id = NEW.work_item_id AND status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper'\n             AND deleted_at IS NULL;\n         END"]
["trigger","history_execution_head_observed","work_executions","CREATE TRIGGER history_execution_head_observed\n         AFTER UPDATE OF pr_head_after, revision_stop_contributed_head ON work_executions\n         WHEN NULLIF(COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after), '') IS NOT NULL\n           AND COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after)\n               IS NOT COALESCE(OLD.revision_stop_contributed_head, OLD.pr_head_after)\n         BEGIN\n           UPDATE work_executions SET pr_head_recorded_at = strftime('%s','now') WHERE id = NEW.id;\n         END"]
["trigger","history_execution_insert_head","work_executions","CREATE TRIGGER history_execution_insert_head\n         AFTER INSERT ON work_executions\n         WHEN NULLIF(COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after), '') IS NOT NULL\n           AND NEW.pr_head_recorded_at IS NULL\n         BEGIN\n           UPDATE work_executions SET pr_head_recorded_at = strftime('%s','now') WHERE id = NEW.id;\n         END"]
["trigger","history_question_insert_withdrawn","operator_questions","CREATE TRIGGER history_question_insert_withdrawn\n         AFTER INSERT ON operator_questions\n         WHEN NEW.status = 'withdrawn' AND NEW.withdrawn_at IS NULL\n         BEGIN\n           UPDATE operator_questions SET withdrawn_at = strftime('%s','now') WHERE id = NEW.id;\n         END"]
["trigger","history_question_withdrawn","operator_questions","CREATE TRIGGER history_question_withdrawn\n         AFTER UPDATE OF status ON operator_questions\n         WHEN NEW.status = 'withdrawn' AND OLD.status != 'withdrawn'\n         BEGIN\n           UPDATE operator_questions SET withdrawn_at = strftime('%s','now') WHERE id = NEW.id;\n         END"]
["trigger","history_revision_delivered","tasks","CREATE TRIGGER history_revision_delivered\n         AFTER UPDATE OF status ON tasks\n         WHEN NEW.kind = 'revision' AND NEW.status IN ('in_review', 'done')\n           AND OLD.status NOT IN ('in_review', 'done') AND NEW.revision_delivered_at IS NULL\n         BEGIN\n           UPDATE tasks SET revision_delivered_at = strftime('%s','now') WHERE id = NEW.id;\n         END"]
["trigger","history_revision_insert_delivered","tasks","CREATE TRIGGER history_revision_insert_delivered\n         AFTER INSERT ON tasks\n         WHEN NEW.kind = 'revision' AND NEW.status IN ('in_review', 'done')\n           AND NEW.revision_delivered_at IS NULL\n         BEGIN\n           UPDATE tasks SET revision_delivered_at = COALESCE(NEW.completed_at, strftime('%s','now'))\n           WHERE id = NEW.id;\n         END"]
["trigger","immutable_guide_comment_context","work_comments","CREATE TRIGGER immutable_guide_comment_context\n         BEFORE UPDATE OF artifact_kind, artifact_id, guide_version_id, guide_context_json,\n                          anchor_json, doc_version, plain_text_projection_version ON work_comments\n         WHEN OLD.guide_version_id IS NOT NULL\n         BEGIN SELECT RAISE(ABORT, 'guide comment authored context is immutable'); END"]
["trigger","merge_intents_clear_dequeue_on_end","merge_intents","CREATE TRIGGER merge_intents_clear_dequeue_on_end\n         AFTER UPDATE OF status ON merge_intents\n         WHEN OLD.status = 'active' AND NEW.status != 'active'\n         BEGIN\n             UPDATE tasks\n             SET github_dequeue_reason = NULL,\n                 github_dequeue_pr_url = NULL,\n                 github_dequeue_at = NULL, github_dequeue_head_sha = NULL\n             WHERE id = NEW.work_item_id\n               AND github_dequeue_reason = 'merge_conflict'\n               AND COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_intent_end_reconciliation'), 1)\n               AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = NEW.pr_url);\n         END"]
["trigger","merge_intents_end_automatic_on_head_move","tasks","CREATE TRIGGER merge_intents_end_automatic_on_head_move\n         AFTER UPDATE OF pr_head_sha ON tasks\n         WHEN NEW.pr_head_sha IS NOT OLD.pr_head_sha\n         BEGIN\n            UPDATE merge_intents SET\n                status = 'invalidated',\n                reason = 'changed_outside_remediation',\n                detail = 'Automatic merge ended: the PR head changed. The new head must qualify again.',\n                decided_head_sha = NEW.pr_head_sha,\n                ended_at = strftime('%s', 'now'),\n                fix_owed_since = NULL\n            WHERE work_item_id = NEW.id\n              AND status = 'active'\n              AND origin = 'automatic';\n         END"]
["trigger","merge_intents_end_on_revision","tasks","CREATE TRIGGER merge_intents_end_on_revision\n         AFTER INSERT ON tasks\n         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL\n         BEGIN\n            UPDATE merge_intents SET\n                status = 'invalidated',\n                reason = 'non_remediation_revision',\n                detail = CASE\n                    WHEN origin = 'automatic' THEN 'Automatic merge ended: a revision started. The new head must qualify again.'\n                    WHEN NEW.created_via LIKE 'pr_review:%'\n                        THEN 'Merge request ended: the automatic review asked for changes after the merge was requested. The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'\n                    ELSE 'Merge request ended: a revision started that is not an automatic CI or conflict fix. The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'\n                END,\n                ended_at = strftime('%s', 'now'),\n                fix_owed_since = NULL\n            WHERE work_item_id = NEW.parent_task_id AND status = 'active'\n              AND (\n                    origin = 'automatic'\n                    OR (\n                        NEW.created_via NOT LIKE 'ci-fix:%'\n                        AND NEW.created_via NOT LIKE 'merge-conflict:%'\n             AND NOT (\n                 NEW.created_via LIKE 'pr_review:%'\n                 AND NEW.created_via NOT LIKE 'pr_review:scope%'\n                 AND NEW.created_via NOT LIKE 'pr_review:post_merge:%'\n                 AND COALESCE(reason, '') IN ('waiting_for_review_fix', 'awaiting_delta_review')\n             )\n                    )\n                  );\n         END"]
["trigger","merge_intents_follow_task","tasks","CREATE TRIGGER merge_intents_follow_task\n         AFTER UPDATE OF status, blocked_reason, deleted_at, pr_url, parked_at, review_required_state ON tasks\n         WHEN EXISTS (SELECT 1 FROM merge_intents WHERE work_item_id = NEW.id AND on_card = 1)\n         BEGIN\n            UPDATE merge_intents SET\n                status = CASE\n                    WHEN NEW.deleted_at IS NOT NULL THEN 'closed'\n                    WHEN NEW.pr_url IS NOT OLD.pr_url THEN 'withdrawn'\n                    WHEN NEW.status IN ('done', 'archived') THEN 'closed'\n                    WHEN NEW.status NOT IN ('in_review', 'blocked') THEN 'withdrawn'\n                    ELSE 'invalidated' END,\n                reason = CASE\n                    WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'\n                    WHEN NEW.pr_url IS NOT OLD.pr_url THEN 'pr_rebound'\n                    WHEN NEW.status IN ('done', 'archived') THEN 'task_finished'\n                    WHEN NEW.status NOT IN ('in_review', 'blocked') THEN 'moved_out_of_review'\n                    WHEN (NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL) THEN 'parked'\n                    WHEN (NEW.review_required_state = 'changes_requested' AND OLD.review_required_state IS NOT 'changes_requested') THEN 'changes_requested'\n                    ELSE 'blocked' END,\n                detail = CASE\n                    WHEN NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR NEW.status NOT IN ('in_review', 'blocked') THEN NULL\n                    WHEN (NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL) THEN 'Merge request ended: this item was parked. Merge again when it is ready.'\n                    WHEN (NEW.review_required_state = 'changes_requested' AND OLD.review_required_state IS NOT 'changes_requested')\n                        THEN 'Merge request ended: a reviewer requested changes. Merge again once they are addressed.'\n                    ELSE 'Merge request ended: this item became blocked on something an automatic fix does not handle. Merge again once it is unblocked.' END,\n                ended_at = strftime('%s', 'now'),\n                fix_owed_since = NULL\n            WHERE work_item_id = NEW.id AND status = 'active'\n              AND (NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR NEW.status NOT IN ('in_review', 'blocked')\n                   OR (NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL) OR (NEW.review_required_state = 'changes_requested' AND OLD.review_required_state IS NOT 'changes_requested') OR (NEW.status = 'blocked' AND COALESCE(NEW.blocked_reason, '') NOT IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted') AND (NEW.status IS NOT OLD.status OR NEW.blocked_reason IS NOT OLD.blocked_reason)));\n            UPDATE merge_intents SET on_card = 0\n            WHERE work_item_id = NEW.id AND on_card = 1\n              AND (NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR NEW.status NOT IN ('in_review', 'blocked'));\n         END"]
["trigger","merge_lifecycle_accepted","merge_intents","CREATE TRIGGER merge_lifecycle_accepted AFTER INSERT ON merge_intents\n         WHEN 1 BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'accepted', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', NEW.approved_head_sha, 'surface', 'engine_internal',\n                        'origin', NEW.origin, 'decision_id', NEW.decision_id,\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'record_merge_intent_in_tx'), NEW.status, CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);\n         END"]
["trigger","merge_lifecycle_dequeued","merge_intents","CREATE TRIGGER merge_lifecycle_dequeued AFTER UPDATE ON merge_intents\n         WHEN NEW.last_dequeue_at IS NOT OLD.last_dequeue_at BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'dequeued', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',\n                        'origin', NEW.origin, 'decision_id', NEW.decision_id,\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'note_merge_intent_left_queue'), NEW.last_dequeue_reason, CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);\n         END"]
["trigger","merge_lifecycle_ended","merge_intents","CREATE TRIGGER merge_lifecycle_ended AFTER UPDATE ON merge_intents\n         WHEN NEW.status IS NOT OLD.status AND NEW.status != 'active' BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'cleared' END, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', COALESCE(NEW.decided_head_sha, (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.approved_head_sha), 'surface', 'engine_internal',\n                        'origin', NEW.origin, 'decision_id', NEW.decision_id,\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), CASE WHEN NEW.reason = 'new_request' THEN 'record_merge_intent_in_tx' WHEN NEW.reason = 'non_remediation_revision' THEN 'merge_intents_end_on_revision' WHEN NEW.reason IN ('task_deleted', 'pr_rebound', 'task_finished', 'moved_out_of_review', 'parked', 'changes_requested', 'blocked') THEN 'merge_intents_follow_task' ELSE 'end_merge_intent' END), COALESCE(NEW.reason, NEW.status), CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);\n         END"]
["trigger","merge_lifecycle_github_outcome","github_merge_intents","CREATE TRIGGER merge_lifecycle_github_outcome AFTER UPDATE ON github_merge_intents\n         WHEN NEW.status IS NOT OLD.status BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', CASE WHEN NEW.status = 'merged' THEN 'merged' WHEN NEW.status = 'dequeued' THEN 'dequeued' ELSE 'attempt_ended' END, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', COALESCE((SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.head_sha), 'surface', 'engine_internal',\n                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'github_merge_intents.status'), NEW.status, NULL);\n         END"]
["trigger","merge_lifecycle_github_submitted","github_merge_intents","CREATE TRIGGER merge_lifecycle_github_submitted AFTER INSERT ON github_merge_intents\n         WHEN 1 BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'enqueued', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', NEW.head_sha, 'surface', 'engine_internal',\n                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'record_github_merge_intent_in_tx'), 'github_accepted', NULL);\n         END"]
["trigger","merge_lifecycle_trunk_outcome","trunk_merge_intents","CREATE TRIGGER merge_lifecycle_trunk_outcome AFTER UPDATE ON trunk_merge_intents\n         WHEN NEW.status IS NOT OLD.status BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'attempt_ended' END, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',\n                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'retire_trunk_merge_intent'), NEW.status, NULL);\n         END"]
["trigger","merge_lifecycle_trunk_recorded","trunk_merge_intents","CREATE TRIGGER merge_lifecycle_trunk_recorded AFTER INSERT ON trunk_merge_intents\n         WHEN 1 BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'attempt_recorded', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',\n                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'insert_trunk_merge_intent'), COALESCE(NEW.last_trunk_state, 'trunk_submission_pending'), NULL);\n         END"]
["trigger","merge_lifecycle_trunk_resubmitted","trunk_merge_intents","CREATE TRIGGER merge_lifecycle_trunk_resubmitted AFTER UPDATE ON trunk_merge_intents\n         WHEN NEW.submit_count > OLD.submit_count BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'enqueued', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',\n                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'record_trunk_merge_intent_resubmit'), 'trunk_resubmitted', NULL);\n         END"]
["trigger","merge_lifecycle_trunk_state","trunk_merge_intents","CREATE TRIGGER merge_lifecycle_trunk_state AFTER UPDATE ON trunk_merge_intents\n         WHEN NEW.last_trunk_state IS NOT OLD.last_trunk_state BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'queue_state', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',\n                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'record_trunk_merge_intent_state'), NEW.last_trunk_state, NULL);\n         END"]
["trigger","merge_lifecycle_waiting","merge_intents","CREATE TRIGGER merge_lifecycle_waiting AFTER UPDATE ON merge_intents\n         WHEN NEW.status = 'active' AND NEW.reason = 'waiting_for_checks' AND NEW.reason IS NOT OLD.reason BEGIN\n         INSERT INTO task_status_audit\n            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)\n         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'deferred', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,\n                        'head_sha', NEW.approved_head_sha, 'surface', 'engine_internal',\n                        'origin', NEW.origin, 'decision_id', NEW.decision_id,\n                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),\n            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n            strftime('%s', 'now'),\n            COALESCE((SELECT basis FROM task_status_audit_context), 'record_waiting_merge_intent'), NEW.reason, CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);\n         END"]
["trigger","merge_repair_note_clear_on_head","tasks","CREATE TRIGGER merge_repair_note_clear_on_head\n         AFTER UPDATE OF pr_head_sha ON tasks\n         WHEN NULLIF(TRIM(NEW.pr_head_sha), '') IS NOT NULL\n         BEGIN\n            UPDATE merge_intents SET on_card = 0\n            WHERE work_item_id = NEW.id AND status = 'needs_review' AND on_card = 1\n              AND decided_head_sha != TRIM(NEW.pr_head_sha)\n              AND id IN (SELECT intent_id FROM merge_request_endings);\n         END"]
["trigger","operator_question_links_canonical_withdrawn","operator_questions","CREATE TRIGGER operator_question_links_canonical_withdrawn\nAFTER UPDATE OF status ON operator_questions\nWHEN OLD.status = 'open'\n  AND NEW.status = 'withdrawn'\n  AND COALESCE(NEW.withdrawn_reason, '') != 'dismissed'\nBEGIN\n    UPDATE operator_question_links\n    SET status = 'withdrawn',\n        withdrawn_reason = 'canonical_withdrawn',\n        resolved_at = strftime('%s', 'now')\n    WHERE canonical_question_id = NEW.id\n      AND status = 'open'\n      AND NOT EXISTS (\n          SELECT 1 FROM tasks t\n          WHERE t.id = operator_question_links.work_item_id\n            AND t.deleted_at IS NULL\n            AND t.status NOT IN ('done', 'archived')\n      );\n\n    INSERT INTO operator_questions\n        (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)\n    SELECT\n        'oq_prom_' || l.id,\n        l.work_item_id,\n        l.execution_id,\n        l.proposal_id,\n        COALESCE(l.question_json, NEW.question_json),\n        'open',\n        NULL,\n        l.created_at,\n        NEW.stuck_classification\n    FROM operator_question_links l\n    WHERE l.canonical_question_id = NEW.id\n      AND l.status = 'open'\n      AND NOT EXISTS (\n          SELECT 1 FROM operator_questions q2\n          WHERE q2.work_item_id = l.work_item_id\n            AND q2.status = 'open' AND COALESCE(q2.question_kind, 'worker') = 'worker'\n      )\n    ORDER BY l.created_at ASC, l.id ASC\n    LIMIT 1;\n\n    UPDATE operator_question_links\n    SET status = 'withdrawn',\n        withdrawn_reason = 'promoted_to_canonical',\n        resolved_at = strftime('%s', 'now')\n    WHERE canonical_question_id = NEW.id\n      AND status = 'open'\n      AND EXISTS (\n          SELECT 1 FROM operator_questions q\n          WHERE q.id = 'oq_prom_' || operator_question_links.id\n      );\n\n    UPDATE operator_question_links\n    SET canonical_question_id = (\n        SELECT q.id FROM operator_questions q\n        JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id\n        WHERE pl.canonical_question_id = NEW.id\n          AND pl.withdrawn_reason = 'promoted_to_canonical'\n          AND q.status = 'open'\n        ORDER BY pl.created_at ASC, pl.id ASC\n        LIMIT 1\n    )\n    WHERE canonical_question_id = NEW.id\n      AND status = 'open'\n      AND EXISTS (\n          SELECT 1 FROM operator_questions q\n          JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id\n          WHERE pl.canonical_question_id = NEW.id\n            AND pl.withdrawn_reason = 'promoted_to_canonical'\n            AND q.status = 'open'\n      );\n\n    UPDATE tasks\n    SET blocked_detail = (\n        SELECT json_extract(q.question_json, '$.text')\n        FROM operator_questions q\n        WHERE q.work_item_id = tasks.id AND q.status = 'open'\n        ORDER BY q.created_at DESC, q.id DESC\n        LIMIT 1\n    )\n    WHERE status = 'blocked'\n      AND blocked_reason = 'awaiting_operator_answer'\n      AND id IN (\n          SELECT pl.work_item_id FROM operator_question_links pl\n          WHERE pl.canonical_question_id = NEW.id\n            AND pl.withdrawn_reason = 'promoted_to_canonical'\n      );\n\n    UPDATE tasks\n    SET blocked_detail = (\n        SELECT 'Waiting on shared question on \"' || COALESCE(NULLIF(TRIM(ct.name), ''), 'another item') || '\": ' || json_extract(q.question_json, '$.text')\n        FROM operator_question_links l\n        JOIN operator_questions q ON q.id = l.canonical_question_id\n        JOIN tasks ct ON ct.id = q.work_item_id\n        WHERE l.work_item_id = tasks.id AND l.status = 'open' AND q.status = 'open'\n        ORDER BY l.created_at DESC, l.id DESC\n        LIMIT 1\n    )\n    WHERE status = 'blocked'\n      AND blocked_reason = 'awaiting_operator_answer'\n      AND id IN (\n          SELECT l.work_item_id FROM operator_question_links l\n          JOIN operator_question_links pl ON l.canonical_question_id = 'oq_prom_' || pl.id\n          WHERE pl.canonical_question_id = NEW.id\n            AND pl.withdrawn_reason = 'promoted_to_canonical'\n            AND l.status = 'open'\n      );\n\n    -- If no linked item could take an immediate `open` slot (for example,\n    -- every remaining linked item already holds its own open card), queue\n    -- those links as `pending_gatekeeper` behind the occupying card so they\n    -- promote onto the Kanban surface once that card is resolved.\n    INSERT INTO operator_questions\n        (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)\n    SELECT\n        'oq_prom_' || l.id,\n        l.work_item_id,\n        l.execution_id,\n        l.proposal_id,\n        COALESCE(l.question_json, NEW.question_json),\n        'pending_gatekeeper',\n        NULL,\n        l.created_at,\n        NEW.stuck_classification\n    FROM operator_question_links l\n    WHERE l.canonical_question_id = NEW.id\n      AND l.status = 'open'\n      AND EXISTS (\n          SELECT 1 FROM operator_questions q2\n          WHERE q2.work_item_id = l.work_item_id\n            AND q2.status = 'open' AND COALESCE(q2.question_kind, 'worker') = 'worker'\n      );\n\n    UPDATE operator_question_links\n    SET status = 'withdrawn',\n        withdrawn_reason = 'promoted_to_canonical',\n        resolved_at = strftime('%s', 'now')\n    WHERE canonical_question_id = NEW.id\n      AND status = 'open'\n      AND EXISTS (\n          SELECT 1 FROM operator_questions q\n          WHERE q.id = 'oq_prom_' || operator_question_links.id\n      );\n\n    UPDATE operator_question_links\n    SET status = 'withdrawn',\n        withdrawn_reason = 'canonical_withdrawn',\n        resolved_at = strftime('%s', 'now')\n    WHERE canonical_question_id = NEW.id\n      AND status = 'open';\nEND"]
["trigger","operator_question_links_task_override","tasks","CREATE TRIGGER operator_question_links_task_override\n        AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks\n        WHEN NEW.deleted_at IS NOT OLD.deleted_at\n          OR NEW.status IS NOT OLD.status\n          OR NEW.blocked_reason IS NOT OLD.blocked_reason\n        BEGIN\n            UPDATE operator_question_links\n            SET status = 'withdrawn', withdrawn_reason = CASE\n                WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'\n                WHEN NEW.status != 'blocked' THEN 'status_edited'\n                ELSE 'reason_edited' END\n            WHERE work_item_id = NEW.id AND status = 'open'\n              AND (NEW.deleted_at IS NOT NULL\n                OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')\n                OR (NEW.blocked_reason IS NOT OLD.blocked_reason\n                    AND NEW.blocked_reason IS NOT 'awaiting_operator_answer'));\n        END"]
["trigger","operator_questions_task_override","tasks","CREATE TRIGGER operator_questions_task_override\n         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks\n         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)\n           AND (NEW.deleted_at IS NOT OLD.deleted_at\n             OR NEW.status IS NOT OLD.status\n             OR NEW.blocked_reason IS NOT OLD.blocked_reason)\n         BEGIN\n             UPDATE operator_questions\n             SET status = 'withdrawn', withdrawn_reason = CASE\n                 WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'\n                 WHEN NEW.status != 'blocked' THEN 'status_edited'\n                 ELSE 'reason_edited' END\n             WHERE work_item_id = NEW.id\n               AND status IN ('open', 'pending_gatekeeper')\n               AND (COALESCE(question_kind, 'worker') NOT IN ('candidate_review', 'origin_gap'))\n               AND (status = 'open'\n                 OR NEW.deleted_at IS NOT NULL\n                 OR COALESCE((SELECT actor FROM task_status_audit_context), 'engine') != 'engine')\n               AND (NEW.deleted_at IS NOT NULL\n                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')\n                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason\n                     AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')\n                       OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));\n         END"]
["trigger","origin_gaps_origin_deleted","tasks","CREATE TRIGGER origin_gaps_origin_deleted\n         AFTER UPDATE OF deleted_at ON tasks\n         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL\n         BEGIN\n             -- Move a deleted revision's gaps to its live chain root. Move the\n             -- open question only when the root has no open origin-gap card.\n             UPDATE operator_questions\n             SET work_item_id = (\n                 SELECT g.chain_root_id FROM origin_gaps g\n                 WHERE g.question_id = operator_questions.id\n             )\n             WHERE status = 'open'\n               AND COALESCE(question_kind, 'worker') = 'origin_gap'\n               AND work_item_id = NEW.id\n               AND id IN (\n                   SELECT g.question_id FROM origin_gaps g\n                   WHERE g.origin_task_id = NEW.id\n                     AND g.state = 'open'\n                     AND g.chain_root_id != NEW.id\n                     AND EXISTS (\n                         SELECT 1 FROM tasks root\n                         WHERE root.id = g.chain_root_id AND root.deleted_at IS NULL\n                     )\n                     AND NOT EXISTS (\n                         SELECT 1 FROM operator_questions other\n                         WHERE other.work_item_id = g.chain_root_id\n                           AND other.status = 'open'\n                           AND COALESCE(other.question_kind, 'worker') = 'origin_gap'\n                     )\n               );\n\n             -- If the root already has an origin-gap card, this gap waits as\n             -- pending instead of overwriting the unrelated open question.\n             UPDATE operator_questions\n             SET status = 'withdrawn', withdrawn_reason = 'origin_deleted'\n             WHERE status = 'open'\n               AND COALESCE(question_kind, 'worker') = 'origin_gap'\n               AND work_item_id = NEW.id\n               AND id IN (\n                   SELECT g.question_id FROM origin_gaps g\n                   WHERE g.origin_task_id = NEW.id\n                     AND g.state = 'open'\n                     AND g.chain_root_id != NEW.id\n                     AND EXISTS (\n                         SELECT 1 FROM tasks root\n                         WHERE root.id = g.chain_root_id AND root.deleted_at IS NULL\n                     )\n                     AND EXISTS (\n                         SELECT 1 FROM operator_questions other\n                         WHERE other.work_item_id = g.chain_root_id\n                           AND other.status = 'open'\n                           AND COALESCE(other.question_kind, 'worker') = 'origin_gap'\n                     )\n               );\n             UPDATE origin_gaps\n             SET state = 'pending', question_id = NULL, updated_at = strftime('%s', 'now')\n             WHERE origin_task_id = NEW.id\n               AND state = 'open'\n               AND question_id IN (\n                   SELECT id FROM operator_questions\n                   WHERE status = 'withdrawn' AND withdrawn_reason = 'origin_deleted'\n                     AND work_item_id = NEW.id\n               );\n\n             UPDATE origin_gaps\n             SET origin_task_id = chain_root_id, updated_at = strftime('%s', 'now')\n             WHERE origin_task_id = NEW.id\n               AND state IN ('pending', 'open')\n               AND chain_root_id != NEW.id\n               AND EXISTS (\n                   SELECT 1 FROM tasks root\n                   WHERE root.id = origin_gaps.chain_root_id AND root.deleted_at IS NULL\n               );\n\n             -- No live chain root remains: close the gap but keep its durable\n             -- record, and close its open card without an answer.\n             UPDATE operator_questions\n             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'\n             WHERE status = 'open'\n               AND COALESCE(question_kind, 'worker') = 'origin_gap'\n               AND work_item_id = NEW.id\n               AND id IN (\n                   SELECT question_id FROM origin_gaps\n                   WHERE origin_task_id = NEW.id AND state IN ('open', 'pending')\n               );\n             UPDATE origin_gaps\n             SET state = 'closed', closure_reason = 'origin_deleted',\n                 updated_at = strftime('%s', 'now')\n             WHERE origin_task_id = NEW.id AND state IN ('open', 'pending');\n\n             -- A root can be deleted while a live revision still carries the\n             -- gap. Keep the revision as the live origin and chain root.\n             UPDATE origin_gaps\n             SET chain_root_id = origin_task_id, updated_at = strftime('%s', 'now')\n             WHERE chain_root_id = NEW.id\n               AND origin_task_id != NEW.id\n               AND state IN ('open', 'pending')\n               AND EXISTS (\n                   SELECT 1 FROM tasks t\n                   WHERE t.id = origin_gaps.origin_task_id AND t.deleted_at IS NULL\n               );\n             UPDATE operator_questions\n             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'\n             WHERE status = 'open'\n               AND COALESCE(question_kind, 'worker') = 'origin_gap'\n               AND id IN (\n                   SELECT question_id FROM origin_gaps\n                   WHERE chain_root_id = NEW.id AND state IN ('open', 'pending')\n               );\n             UPDATE origin_gaps\n             SET state = 'closed', closure_reason = 'origin_deleted',\n                 updated_at = strftime('%s', 'now')\n             WHERE chain_root_id = NEW.id AND state IN ('open', 'pending');\n         END"]
["trigger","parking_audit_parked_at","tasks","CREATE TRIGGER parking_audit_parked_at\nAFTER UPDATE OF parked_at ON tasks\nWHEN OLD.parked_at IS NOT NEW.parked_at\nBEGIN\n    INSERT INTO parking_audit_sink (work_item_id, old_value, new_value, actor, changed_at, basis)\n    VALUES (\n        NEW.id, OLD.parked_at, NEW.parked_at,\n        COALESCE((SELECT actor FROM parking_audit_context), NEW.last_status_actor),\n        strftime('%s','now'),\n        COALESCE((SELECT basis FROM parking_audit_context), 'unattributed_write')\n    );\nEND"]
["trigger","post_start_execution_classification","work_executions","CREATE TRIGGER post_start_execution_classification\n         AFTER UPDATE OF last_error, launch_failed, started_at, terminal_cause, run_done_outcome ON work_executions\n         WHEN NEW.status = OLD.status BEGIN\n             DELETE FROM post_start_members WHERE execution_id = NEW.id\n               AND NOT EXISTS (SELECT 1 FROM work_executions x WHERE x.id = NEW.id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),\n                 (SELECT r.error_text FROM work_runs r\n                  WHERE r.execution_id = x.id\n                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))\n         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'\n              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites')));\n             INSERT OR IGNORE INTO post_start_members(execution_id, sequence, island, work_item_id, finish_epoch)\n             SELECT x.id, t.sequence, t.island, x.work_item_id,\n                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER))\n             FROM work_executions x CROSS JOIN post_start_terminals t ON t.execution_id = x.id\n             WHERE x.id = NEW.id AND t.island IS NOT NULL AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),\n                 (SELECT r.error_text FROM work_runs r\n                  WHERE r.execution_id = x.id\n                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))\n         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'\n              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites'));\n         END"]
["trigger","post_start_execution_insert","work_executions","CREATE TRIGGER post_start_execution_insert AFTER INSERT ON work_executions\n         WHEN NEW.status IN ('completed', 'failed', 'orphaned', 'abandoned') BEGIN\n             INSERT INTO post_start_terminals(execution_id) VALUES (NEW.id);\n         END"]
["trigger","post_start_execution_terminal","work_executions","CREATE TRIGGER post_start_execution_terminal AFTER UPDATE OF status ON work_executions\n         WHEN NEW.status <> OLD.status BEGIN\n             DELETE FROM post_start_members WHERE execution_id = NEW.id;\n             DELETE FROM post_start_terminals WHERE execution_id = NEW.id;\n             INSERT INTO post_start_terminals(execution_id)\n             SELECT NEW.id WHERE NEW.status IN ('completed', 'failed', 'orphaned', 'abandoned');\n         END"]
["trigger","post_start_member_delete","post_start_members","CREATE TRIGGER post_start_member_delete AFTER DELETE ON post_start_members BEGIN\n             UPDATE post_start_islands SET failures = failures - 1,\n                 distinct_items = distinct_items - (\n                     SELECT failures = 1 FROM post_start_items\n                     WHERE island = OLD.island AND work_item_id = OLD.work_item_id),\n                 recent_items = (SELECT COUNT(DISTINCT work_item_id) FROM (\n                     SELECT work_item_id FROM post_start_members WHERE island = OLD.island\n                     ORDER BY sequence DESC LIMIT 5))\n             WHERE id = OLD.island;\n             UPDATE post_start_items SET failures = failures - 1\n             WHERE island = OLD.island AND work_item_id = OLD.work_item_id;\n             DELETE FROM post_start_items WHERE island = OLD.island\n                 AND work_item_id = OLD.work_item_id AND failures = 0;\n         END"]
["trigger","post_start_member_insert","post_start_members","CREATE TRIGGER post_start_member_insert AFTER INSERT ON post_start_members BEGIN\n             INSERT INTO post_start_items(island, work_item_id, failures)\n             VALUES (NEW.island, NEW.work_item_id, 1)\n             ON CONFLICT(island, work_item_id) DO UPDATE SET failures = failures + 1;\n             UPDATE post_start_islands SET failures = failures + 1,\n                 distinct_items = distinct_items + (\n                     SELECT failures = 1 FROM post_start_items\n                     WHERE island = NEW.island AND work_item_id = NEW.work_item_id),\n                 recent_items = (SELECT COUNT(DISTINCT work_item_id) FROM (\n                     SELECT work_item_id FROM post_start_members WHERE island = NEW.island\n                     ORDER BY sequence DESC LIMIT 5))\n             WHERE id = NEW.island;\n         END"]
["trigger","post_start_run_insert","work_runs","CREATE TRIGGER post_start_run_insert AFTER INSERT ON work_runs BEGIN\n                 UPDATE work_executions SET last_error = last_error\n                 WHERE id = NEW.execution_id AND status IN ('failed', 'orphaned', 'abandoned')\n                   AND NULLIF(TRIM(last_error), '') IS NULL;\n             END"]
["trigger","post_start_run_update","work_runs","CREATE TRIGGER post_start_run_update AFTER UPDATE OF error_text ON work_runs BEGIN\n                 UPDATE work_executions SET last_error = last_error\n                 WHERE id = NEW.execution_id AND status IN ('failed', 'orphaned', 'abandoned')\n                   AND NULLIF(TRIM(last_error), '') IS NULL;\n             END"]
["trigger","post_start_terminal_insert","post_start_terminals","CREATE TRIGGER post_start_terminal_insert AFTER INSERT ON post_start_terminals BEGIN\n             INSERT INTO post_start_islands(driver, worker_kind)\n             SELECT TRIM(x.driver), CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END FROM work_executions x\n             WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         \n          AND x.status <> 'completed'\n               AND NOT EXISTS (SELECT 1 FROM post_start_pairs p\n                               WHERE p.driver = TRIM(x.driver) AND p.worker_kind = CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END);\n             INSERT OR IGNORE INTO post_start_pairs(driver, worker_kind, island)\n             SELECT TRIM(x.driver), CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END, last_insert_rowid() FROM work_executions x\n             WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         \n          AND x.status <> 'completed';\n             UPDATE post_start_terminals SET island = (\n                 SELECT p.island FROM work_executions x JOIN post_start_pairs p\n                 ON p.driver = TRIM(x.driver) AND p.worker_kind = CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END\n                 WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         \n          AND x.status <> 'completed')\n             WHERE sequence = NEW.sequence;\n             INSERT INTO post_start_members(execution_id, sequence, island, work_item_id, finish_epoch)\n             SELECT x.id, NEW.sequence, t.island, x.work_item_id,\n                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER))\n             FROM work_executions x CROSS JOIN post_start_terminals t ON t.execution_id = x.id\n             WHERE x.id = NEW.execution_id AND t.island IS NOT NULL AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),\n                 (SELECT r.error_text FROM work_runs r\n                  WHERE r.execution_id = x.id\n                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))\n         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'\n              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites'));\n             DELETE FROM post_start_pairs WHERE (driver, worker_kind) IN (\n                 SELECT TRIM(x.driver), CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END FROM work_executions x\n                 WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')\n         AND x.started_at IS NOT NULL\n         AND NULLIF(TRIM(x.driver), '') IS NOT NULL\n         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))\n         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),\n                 (SELECT r.error_text FROM work_runs r\n                  WHERE r.execution_id = x.id\n                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))\n         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'\n              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites')) AND x.status = 'completed');\n             DELETE FROM post_start_pairs WHERE (driver, worker_kind) IN (\n                 SELECT driver, worker_kind FROM post_start_resets WHERE sequence = NEW.sequence);\n         END"]
["trigger","project_postmortem_project_done","projects","CREATE TRIGGER project_postmortem_project_done\n        AFTER UPDATE OF status ON projects\n        WHEN NEW.status = 'done' AND OLD.status != 'done'\n        BEGIN\n            INSERT OR IGNORE INTO project_postmortem_signals VALUES (NEW.id);\n        END"]
["trigger","project_postmortem_task_changed","tasks","CREATE TRIGGER project_postmortem_task_changed\n        AFTER UPDATE OF status, project_id, deleted_at ON tasks\n        WHEN OLD.project_id IS NOT NULL AND OLD.deleted_at IS NULL\n          AND OLD.kind != 'design_postmortem'\n          AND (OLD.kind != 'design' OR EXISTS (SELECT 1 FROM tasks INDEXED BY tasks_project_idx\n                WHERE project_id = OLD.project_id\n                AND kind IN ('project_task', 'investigation')\n                AND status = 'done' AND deleted_at IS NULL))\n          AND OLD.status NOT IN ('done', 'archived')\n          AND (NEW.status IN ('done', 'archived') OR NEW.deleted_at IS NOT NULL\n               OR NEW.project_id IS NOT OLD.project_id)\n        BEGIN\n            INSERT OR IGNORE INTO project_postmortem_signals VALUES (OLD.project_id);\n        END"]
["trigger","question_link_repoint","operator_question_links","CREATE TRIGGER question_link_repoint AFTER UPDATE OF canonical_question_id ON operator_question_links\n         WHEN NEW.canonical_question_id IS NOT OLD.canonical_question_id AND NEW.status = 'open'\n         BEGIN\n             INSERT OR IGNORE INTO question_promotion_notifications VALUES (NEW.work_item_id);\n         END"]
["trigger","question_promotion_insert","operator_questions","CREATE TRIGGER question_promotion_insert AFTER INSERT ON operator_questions\n         WHEN NEW.id LIKE 'oq_prom_%'\n         BEGIN\n             INSERT OR IGNORE INTO question_promotion_notifications VALUES (NEW.work_item_id);\n         END"]
["trigger","review_driver_batch_wait_epoch","pr_review_batches","CREATE TRIGGER review_driver_batch_wait_epoch\n         AFTER UPDATE OF quota_parked_reason ON pr_review_batches\n         WHEN OLD.quota_parked_reason IS NOT NEW.quota_parked_reason\n         BEGIN\n           INSERT INTO board_review_epoch(work_item_id, epoch) VALUES(NEW.cycle_root_id, 1)\n             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;\n         END"]
["trigger","review_driver_event_epoch","review_driver_events","CREATE TRIGGER review_driver_event_epoch AFTER INSERT ON review_driver_events\n         BEGIN\n           INSERT INTO board_review_epoch(work_item_id, epoch)\n             SELECT cycle_root_id, 1 FROM pr_review_batches WHERE id=NEW.batch_id\n             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;\n         END"]
["trigger","review_driver_execution_wait_epoch","work_executions","CREATE TRIGGER review_driver_execution_wait_epoch\n         AFTER UPDATE OF dispatch_wait_reason, dispatch_not_before_source ON work_executions\n         WHEN NEW.kind='pr_review' AND (OLD.dispatch_wait_reason IS NOT NEW.dispatch_wait_reason\n           OR OLD.dispatch_not_before_source IS NOT NEW.dispatch_not_before_source)\n         BEGIN\n           INSERT INTO board_review_epoch(work_item_id, epoch) VALUES(NEW.work_item_id, 1)\n             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;\n         END"]
["trigger","sol_failure_execution","work_executions","CREATE TRIGGER sol_failure_execution AFTER UPDATE OF status,model,run_undeclared_at,run_done_outcome ON work_executions\n         WHEN NEW.model='gpt-6.1-sol' AND (NEW.status IN ('failed','abandoned')\n             OR NEW.run_undeclared_at IS NOT NULL OR NEW.run_done_outcome='blocked')\n         BEGIN INSERT OR IGNORE INTO sol_failed_work_items VALUES (NEW.work_item_id); END"]
["trigger","sol_failure_run","work_runs","CREATE TRIGGER sol_failure_run AFTER UPDATE OF status ON work_runs\n         WHEN NEW.status IN ('failed','abandoned')\n         BEGIN INSERT OR IGNORE INTO sol_failed_work_items\n             SELECT work_item_id FROM work_executions WHERE id=NEW.execution_id\n             AND (model='gpt-6.1-sol' OR NEW.model='gpt-6.1-sol'); END"]
["trigger","supersede_answer_proposals","work_comments","CREATE TRIGGER supersede_answer_proposals\n         AFTER UPDATE OF status ON work_comments\n         WHEN OLD.status = 'answered' AND NEW.status IN ('awaiting_followup', 'active')\n         BEGIN\n             UPDATE comment_thread_entries\n             SET proposed_edit = json_set(proposed_edit, '$.state', 'superseded')\n             WHERE comment_id = NEW.id AND json_extract(proposed_edit, '$.state') = 'proposed';\n         END"]
["trigger","task_status_audit_abandon_execution","work_executions","CREATE TRIGGER task_status_audit_abandon_execution\n         AFTER UPDATE OF status ON work_executions\n         WHEN NEW.status = 'abandoned' AND OLD.status IS NOT 'abandoned'\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis,\n                 operation_id, reason_code, detail, execution_id, failure_stamp, failure_error,\n                 execution_ever_ran, item_ever_ran)\n            VALUES (NEW.work_item_id, 'execution_abandoned', OLD.status, 'abandoned',\n                COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'),\n                (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context), 'unattributed_write'),\n                (SELECT detail FROM task_status_audit_context),\n                NEW.id,\n                (SELECT dispatch_failed_at FROM tasks WHERE id = NEW.work_item_id),\n                COALESCE(NEW.last_error, (SELECT dispatch_failed_error FROM tasks WHERE id = NEW.work_item_id)),\n                NEW.started_at IS NOT NULL OR EXISTS (SELECT 1 FROM work_runs WHERE execution_id = NEW.id),\n                EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.work_item_id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","task_status_audit_insert_autostart","tasks","CREATE TRIGGER task_status_audit_insert_autostart\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'autostart', NULL, NEW.autostart,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","task_status_audit_insert_blocked_reason","tasks","CREATE TRIGGER task_status_audit_insert_blocked_reason\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'blocked_reason', NULL, NEW.blocked_reason,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_insert_ci_required_state","tasks","CREATE TRIGGER task_status_audit_insert_ci_required_state\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'ci_required_state', NULL, NEW.ci_required_state,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_insert_deferred","tasks","CREATE TRIGGER task_status_audit_insert_deferred\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'deferred', NULL, NEW.deferred,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","task_status_audit_insert_deleted_at","tasks","CREATE TRIGGER task_status_audit_insert_deleted_at\n         AFTER INSERT ON tasks\n         WHEN NEW.deleted_at IS NOT NULL\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)\n            VALUES (NEW.id, 'deleted_at', NULL, NEW.deleted_at,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));\n         END"]
["trigger","task_status_audit_insert_dispatch_failed_reason","tasks","CREATE TRIGGER task_status_audit_insert_dispatch_failed_reason\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'dispatch_failed_reason', NULL, NEW.dispatch_failed_reason,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_insert_pr_head_sha","tasks","CREATE TRIGGER task_status_audit_insert_pr_head_sha\n         AFTER INSERT ON tasks\n         WHEN NEW.pr_head_sha IS NOT NULL\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)\n            VALUES (NEW.id, 'pr_head_sha', NULL, NEW.pr_head_sha,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));\n         END"]
["trigger","task_status_audit_insert_pr_mergeable_state","tasks","CREATE TRIGGER task_status_audit_insert_pr_mergeable_state\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'pr_mergeable_state', NULL, NEW.pr_mergeable_state,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_insert_pr_url","tasks","CREATE TRIGGER task_status_audit_insert_pr_url\n         AFTER INSERT ON tasks\n         WHEN NEW.pr_url IS NOT NULL\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)\n            VALUES (NEW.id, 'pr_url', NULL, NEW.pr_url,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));\n         END"]
["trigger","task_status_audit_insert_status","tasks","CREATE TRIGGER task_status_audit_insert_status\n         AFTER INSERT ON tasks BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'status', NULL, NEW.status,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","task_status_audit_update_autostart","tasks","CREATE TRIGGER task_status_audit_update_autostart\n         AFTER UPDATE OF autostart ON tasks\n         WHEN OLD.autostart IS NOT NEW.autostart \n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'autostart', OLD.autostart, NEW.autostart,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","task_status_audit_update_blocked_reason","tasks","CREATE TRIGGER task_status_audit_update_blocked_reason\n         AFTER UPDATE OF blocked_reason ON tasks\n         WHEN OLD.blocked_reason IS NOT NEW.blocked_reason OR (NEW.blocked_reason = 'worker_failed' AND EXISTS (\n                SELECT 1 FROM task_status_audit_context WHERE basis IN ('blocking_dialog_on_screen','nudge_breaker','declared_blocked','delivered_without_pr','foreign_pr_binding','merged_unsupported_base','operator_no')))\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'blocked_reason', OLD.blocked_reason, NEW.blocked_reason,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_update_ci_required_state","tasks","CREATE TRIGGER task_status_audit_update_ci_required_state\n         AFTER UPDATE OF ci_required_state ON tasks\n         WHEN OLD.ci_required_state IS NOT NEW.ci_required_state \n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'ci_required_state', OLD.ci_required_state, NEW.ci_required_state,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_update_deferred","tasks","CREATE TRIGGER task_status_audit_update_deferred\n         AFTER UPDATE OF deferred ON tasks\n         WHEN OLD.deferred IS NOT NEW.deferred \n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'deferred', OLD.deferred, NEW.deferred,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","task_status_audit_update_deleted_at","tasks","CREATE TRIGGER task_status_audit_update_deleted_at\n         AFTER UPDATE OF deleted_at ON tasks\n         WHEN OLD.deleted_at IS NOT NEW.deleted_at\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)\n            VALUES (NEW.id, 'deleted_at', OLD.deleted_at, NEW.deleted_at,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));\n         END"]
["trigger","task_status_audit_update_dispatch_failed_reason","tasks","CREATE TRIGGER task_status_audit_update_dispatch_failed_reason\n         AFTER UPDATE OF dispatch_failed_reason ON tasks\n         WHEN OLD.dispatch_failed_reason IS NOT NEW.dispatch_failed_reason OR (NEW.dispatch_failed_reason IS NOT NULL AND NEW.dispatch_failed_at IS NOT OLD.dispatch_failed_at)\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'dispatch_failed_reason', OLD.dispatch_failed_reason, NEW.dispatch_failed_reason,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_update_pr_head_sha","tasks","CREATE TRIGGER task_status_audit_update_pr_head_sha\n         AFTER UPDATE OF pr_head_sha ON tasks\n         WHEN OLD.pr_head_sha IS NOT NEW.pr_head_sha\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)\n            VALUES (NEW.id, 'pr_head_sha', OLD.pr_head_sha, NEW.pr_head_sha,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));\n         END"]
["trigger","task_status_audit_update_pr_mergeable_state","tasks","CREATE TRIGGER task_status_audit_update_pr_mergeable_state\n         AFTER UPDATE OF pr_mergeable_state ON tasks\n         WHEN OLD.pr_mergeable_state IS NOT NEW.pr_mergeable_state \n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'pr_mergeable_state', OLD.pr_mergeable_state, NEW.pr_mergeable_state,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NULL, NULL, NULL);\n         END"]
["trigger","task_status_audit_update_pr_url","tasks","CREATE TRIGGER task_status_audit_update_pr_url\n         AFTER UPDATE OF pr_url ON tasks\n         WHEN OLD.pr_url IS NOT NEW.pr_url\n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)\n            VALUES (NEW.id, 'pr_url', OLD.pr_url, NEW.pr_url,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));\n         END"]
["trigger","task_status_audit_update_status","tasks","CREATE TRIGGER task_status_audit_update_status\n         AFTER UPDATE OF status ON tasks\n         WHEN OLD.status IS NOT NEW.status \n         BEGIN\n            INSERT INTO task_status_audit\n                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)\n            VALUES (NEW.id, 'status', OLD.status, NEW.status,\n                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),\n                strftime('%s','now'),\n                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),\n                COALESCE((SELECT reason_code FROM task_status_audit_context),\n                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)\n                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),\n                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (\n    SELECT 1 FROM work_executions we\n    WHERE we.work_item_id = NEW.id\n      AND (we.started_at IS NOT NULL\n           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));\n         END"]
["trigger","tasks_born_parked_in_parked_project","tasks","CREATE TRIGGER tasks_born_parked_in_parked_project\nAFTER INSERT ON tasks\nWHEN NEW.parked_at IS NULL AND NEW.project_id IS NOT NULL\n AND NOT (NEW.kind = 'revision' AND EXISTS (\n    SELECT 1 FROM tasks p WHERE p.id = NEW.parent_task_id\n      AND p.parked_at IS NOT NULL AND p.status NOT IN ('done', 'archived')\n ))\n AND EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id AND parked_at IS NOT NULL)\nBEGIN\n    UPDATE tasks SET\n        parked_at = (SELECT parked_at FROM projects WHERE id = NEW.project_id),\n        parked_by = (SELECT parked_by FROM projects WHERE id = NEW.project_id),\n        parked_reason = (SELECT parked_reason FROM projects WHERE id = NEW.project_id),\n        parked_via = 'project:' || NEW.project_id\n    WHERE id = NEW.id;\nEND"]
["trigger","tasks_born_parked_with_parked_parent","tasks","CREATE TRIGGER tasks_born_parked_with_parked_parent\nAFTER INSERT ON tasks\nWHEN NEW.kind = 'revision' AND NEW.parked_at IS NULL AND NEW.parent_task_id IS NOT NULL\n AND EXISTS (\n    SELECT 1 FROM tasks parent\n    WHERE parent.id = NEW.parent_task_id\n      AND parent.parked_at IS NOT NULL\n      AND parent.status NOT IN ('done', 'archived')\n )\nBEGIN\n    UPDATE tasks SET\n        parked_at = (SELECT parked_at FROM tasks WHERE id = NEW.parent_task_id),\n        parked_by = (SELECT parked_by FROM tasks WHERE id = NEW.parent_task_id),\n        parked_reason = (SELECT parked_reason FROM tasks WHERE id = NEW.parent_task_id),\n        parked_via = (SELECT parked_via FROM tasks WHERE id = NEW.parent_task_id)\n    WHERE id = NEW.id;\nEND"]
["trigger","tasks_park_follows_project_membership","tasks","CREATE TRIGGER tasks_park_follows_project_membership\nAFTER UPDATE OF project_id ON tasks\nWHEN NEW.project_id IS NOT OLD.project_id\nBEGIN\n    UPDATE tasks SET parked_at = NULL, parked_by = NULL, parked_reason = NULL, parked_via = NULL\n    WHERE id = NEW.id AND OLD.project_id IS NOT NULL AND parked_via = 'project:' || OLD.project_id;\n    UPDATE tasks SET\n        parked_at = (SELECT parked_at FROM projects WHERE id = NEW.project_id),\n        parked_by = (SELECT parked_by FROM projects WHERE id = NEW.project_id),\n        parked_reason = (SELECT parked_reason FROM projects WHERE id = NEW.project_id),\n        parked_via = 'project:' || NEW.project_id\n    WHERE id = NEW.id AND parked_at IS NULL AND NEW.project_id IS NOT NULL\n      AND EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id AND parked_at IS NOT NULL);\nEND"]
["trigger","tasks_pr_head_observation_generation","tasks","CREATE TRIGGER tasks_pr_head_observation_generation\n                    AFTER UPDATE OF pr_head_sha, ci_required_state, pr_status_observed_at ON tasks\n                    BEGIN\n                        UPDATE tasks SET pr_head_observation_generation = pr_head_observation_generation + 1\n                        WHERE id = NEW.id;\n                    END"]
["trigger","tasks_reopened_in_parked_project","tasks","CREATE TRIGGER tasks_reopened_in_parked_project\nAFTER UPDATE OF status, deleted_at ON tasks\nWHEN NEW.status NOT IN ('done', 'archived') AND NEW.deleted_at IS NULL\n AND (OLD.status IN ('done', 'archived') OR OLD.deleted_at IS NOT NULL)\n AND NEW.parked_at IS NULL\n AND EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id AND parked_at IS NOT NULL)\nBEGIN\n    UPDATE tasks SET\n        parked_at = (SELECT parked_at FROM projects WHERE id = NEW.project_id),\n        parked_by = (SELECT parked_by FROM projects WHERE id = NEW.project_id),\n        parked_reason = (SELECT parked_reason FROM projects WHERE id = NEW.project_id),\n        parked_via = 'project:' || NEW.project_id\n    WHERE id = NEW.id;\nEND"]
["trigger","work_executions_clear_operator_forced_on_terminal","work_executions","CREATE TRIGGER work_executions_clear_operator_forced_on_terminal\n         AFTER UPDATE OF status ON work_executions\n         WHEN NEW.operator_forced_admission = 1\n          AND NEW.status IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')\n         BEGIN\n           UPDATE work_executions SET operator_forced_admission = 0 WHERE id = NEW.id;\n         END"]
["trigger","work_executions_copy_operator_forced_admission","work_executions","CREATE TRIGGER work_executions_copy_operator_forced_admission\n         AFTER INSERT ON work_executions\n         BEGIN\n           UPDATE work_executions SET operator_forced_admission = 1 WHERE id = NEW.id\n             AND EXISTS (\n               SELECT 1 FROM work_executions AS prev\n               WHERE prev.work_item_id = NEW.work_item_id\n                 AND prev.id != NEW.id\n                 AND prev.operator_forced_admission = 1\n                 AND prev.status NOT IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')\n             );\n         END"]
["view","card_merge_intents","card_merge_intents","CREATE VIEW card_merge_intents AS\n         SELECT work_item_id, json_object(\n    'id', id, 'work_item_id', work_item_id, 'pr_url', pr_url, 'status', status,\n    'approved_head_sha', approved_head_sha, 'decided_head_sha', decided_head_sha,\n    'reason', reason, 'detail', detail, 'automatic_merges', automatic_merges,\n    'retry_at', CASE WHEN status = 'active' AND detail LIKE '%; Boss will retry automatically'\n         THEN (SELECT next_retry_at FROM merge_github_retries WHERE intent_id = merge_intents.id) END,\n         'head_bounce', json(head_bounce), 'requested_at', created_at, 'ended_at', ended_at) AS view_json FROM merge_intents WHERE on_card = 1"]
["view","open_operator_questions","open_operator_questions","CREATE VIEW open_operator_questions AS\n         WITH legacy AS (SELECT\n        oq.work_item_id,\n        json_patch(\n            oq.question_json,\n            json_object(\n                'id', oq.id,\n                'question_kind', COALESCE(oq.question_kind, 'worker'),\n                'asked_at', oq.created_at,\n                'execution_id', COALESCE(oq.execution_id, ''),\n                'run_summary', (\n                    SELECT json_extract(wp.payload_json, '$.summary')\n                    FROM worker_proposals wp\n                    WHERE wp.id = oq.proposal_id\n                ),\n                'provenance', CASE\n                    WHEN oq.gatekeeper_event_id IS NULL THEN NULL\n                    ELSE (\n                        SELECT json_object(\n                            'gatekeeper_event_id', ge.id,\n                            'origin', CASE ge.disposition\n                                WHEN 'forwarded' THEN 'rewritten'\n                                WHEN 'raised_card' THEN 'raised_by_coordinator'\n                                WHEN 'superseded_by_newer_event' THEN 'superseded_by_newer_event'\n                                WHEN 'passthrough_unavailable' THEN 'passthrough_unavailable'\n                                WHEN 'passthrough_timeout' THEN 'passthrough_timeout'\n                                WHEN 'passthrough_loop_cap' THEN 'passthrough_loop_cap'\n                                WHEN 'passthrough_rate_limit' THEN 'passthrough_rate_limit'\n                                ELSE 'passthrough_unavailable'\n                            END,\n                            'decision_summary', ge.decision_summary,\n                            'original_question', CASE\n                                WHEN oq.original_question_json IS NULL THEN NULL\n                                ELSE json_object(\n                                    'text', COALESCE(json_extract(oq.original_question_json, '$.text'), ''),\n                                    'explanation', COALESCE(json_extract(oq.original_question_json, '$.explanation'), ''),\n                                    'run_summary', (\n                                        SELECT json_extract(wp2.payload_json, '$.summary')\n                                        FROM worker_proposals wp2\n                                        WHERE wp2.id = oq.proposal_id\n                                    )\n                                )\n                            END\n                        )\n                        FROM gatekeeper_events ge\n                        WHERE ge.id = oq.gatekeeper_event_id\n                    )\n                END\n            )\n        ) AS view_json\n    FROM operator_questions oq\n    WHERE oq.status = 'open'\n               AND oq.id = COALESCE((SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'worker'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'candidate_review'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'origin_gap')))\n         SELECT legacy.work_item_id, json_patch(legacy.view_json, json_object(\n             '_forward_enabled', COALESCE((SELECT value FROM metadata WHERE key = 'forwarded_question_rewrites'), 'true') != 'false',\n             '_forward_resolution', json((SELECT json_extract(a.detail_json, '$.resolution')\n                 FROM gatekeeper_actions a\n                 WHERE a.gatekeeper_event_id = json_extract(legacy.view_json, '$.provenance.gatekeeper_event_id')\n                   AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'\n                 ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1))\n         )) AS view_json FROM legacy"]
"###;
}
