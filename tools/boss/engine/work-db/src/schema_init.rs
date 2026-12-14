use super::*;

// The baseline keeps tmux identity nullable for remote detached runs and
// historical local rows. Local workers without complete identity enter startup
// quarantine until proven dead. The spawn token is an exact-match adoption key;
// its partial unique index permits NULL rows but rejects duplicate live claims.
// tmux_hosted is the durable stamp written before every local spawn attempt.
#[path = "schema_baseline.rs"]
mod baseline;

/// Databases older than the schema shipped by this release are unsupported.
/// This integer floor is frozen with the legacy migration history.
/// The historical version marker was coarse; 32 is the value stamped by
/// boss-v1.0.707 (cc72dac8), including its final last_error migration.
const SCHEMA_COMPATIBILITY_FLOOR: (&str, u32) = ("1.0.707", 32);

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

// Derive requirements once from the fresh-database SQL, but check every DB.
static BASELINE_OBJECTS: std::sync::LazyLock<Result<std::collections::BTreeSet<String>>> =
    std::sync::LazyLock::new(|| {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(baseline::SQL)?;
        schema_objects(&conn)
    });

fn schema_objects(conn: &Connection) -> Result<std::collections::BTreeSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT type || ' ' || name FROM sqlite_master
         WHERE type IN ('table', 'index', 'trigger') AND name NOT LIKE 'sqlite_%'
         UNION ALL
         SELECT 'column ' || m.name || '.' || p.name
         FROM sqlite_master m JOIN pragma_table_info(m.name) p
         WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'",
    )?;
    Ok(stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Install the floor directly on empty databases. Existing databases
    /// must meet the floor before any data or schema changes are attempted.
    /// Bootstrap integer history once, then apply missing named migrations.
    /// Schema changes and their ledger entries commit atomically.
    pub fn init(&self) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let has_schema: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite_%')",
            [],
            |row| row.get(0),
        )?;
        let version = if table_exists(&tx, "schema_migrations")? {
            None
        } else if has_schema {
            Some(Self::check_schema_floor(&tx)?)
        } else {
            tx.execute_batch(baseline::SQL)?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES ('schema_version', ?1)",
                [SCHEMA_COMPATIBILITY_FLOOR.1.to_string()],
            )?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, CAST(strftime('%s','now') AS INTEGER))",
                [review_verdicts::PR_REVIEW_VERDICTS_SINCE_METADATA_KEY],
            )?;
            Some(SCHEMA_COMPATIBILITY_FLOOR.1)
        };
        // SQLite re-parses every view when a table is altered, dropped or
        // renamed, so a migration that rebuilds a table the candidate views
        // read would fail with "error in view progression_...". Drop them
        // before the migration runner and no registry entry creates them, so no
        // migration ever runs while they exist; they are created below, after
        // migrations, on every open.
        super::progression_candidates::drop_views(&tx)?;
        let known = registry::all();
        migrations::apply(&tx, &known, version)?;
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
        refresh_query_planner_stats(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn check_schema_floor(conn: &Connection) -> Result<u32> {
        let has_metadata: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'metadata')",
            [],
            |row| row.get(0),
        )?;
        let version: Option<String> = if has_metadata {
            conn.query_row("SELECT value FROM metadata WHERE key = 'schema_version'", [], |row| {
                row.get(0)
            })
            .optional()?
        } else {
            None
        };
        let (release, floor) = SCHEMA_COMPATIBILITY_FLOOR;
        let observed = version.as_deref().unwrap_or("0 (unversioned)");
        let parsed = version.as_deref().unwrap_or("0").parse::<u32>().with_context(|| {
            format!(
                "invalid database schema version {observed:?}; compatibility floor is Boss {release} (schema {floor})"
            )
        })?;
        anyhow::ensure!(
            parsed >= floor,
            "database schema version {observed} is below the compatibility floor: Boss {release} (schema {floor}); this database is unsupported"
        );
        if parsed == floor {
            let required = BASELINE_OBJECTS.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
            let actual = schema_objects(conn)?;
            let missing: Vec<_> = required.difference(&actual).cloned().collect();
            anyhow::ensure!(
                missing.is_empty(),
                "database schema version {observed} is below the compatibility floor: Boss {release} (schema {floor}); missing baseline objects: {}; this database is unsupported",
                missing.join(", ")
            );
        }
        Ok(parsed)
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
            path,
            memory: None,
            conn: Arc::new(Mutex::new(conn)),
            boothby_action: Arc::default(),
            engine_rebase_holds: Arc::default(),
            event_bus: Arc::new(EventBus::new()),
            dispatch_events: super::default_dispatch_events(),
            persona_metrics: super::personas::new_metrics_registry(),
            engine_build_identity: None,
            token_generator: super::default_token_generator(),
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
            path,
            memory: None,
            conn: Arc::new(Mutex::new(conn)),
            boothby_action: Arc::default(),
            engine_rebase_holds: Arc::default(),
            event_bus: Arc::new(EventBus::new()),
            dispatch_events: super::default_dispatch_events(),
            persona_metrics: super::personas::new_metrics_registry(),
            engine_build_identity: None,
            token_generator: super::default_token_generator(),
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
        let mut known = registry::all();
        let after_views = format!("{}~probe", crate::progression_candidates::VIEWS_MIGRATION_ID);
        known.push(migrations::Migration {
            id: after_views,
            legacy_version: None,
            apply: record_view_count_probe,
        });
        migrations::apply(&tx, &known, Some(SCHEMA_COMPATIBILITY_FLOOR.1)).unwrap();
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

        let boothby_passes_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'boothby_passes')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(boothby_passes_exists, "expected boothby_passes table in the baseline");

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
fn refresh_query_planner_stats(conn: &Connection) -> Result<()> {
    let has_stats: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
        [],
        |row| row.get(0),
    )?;
    if has_stats {
        conn.execute_batch("PRAGMA optimize")?;
    } else {
        conn.execute_batch("ANALYZE")?;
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

    /// This immutable golden was emitted by run_full_migration_chain on
    /// boss-v1.0.707 (cc72dac8), before deleting that chain. It includes NULL
    /// SQL autoindexes and complete table DDL (column order, defaults, FKs,
    /// CHECK/UNIQUE constraints), explicit indexes, and triggers. It must never
    /// be regenerated from the baseline being tested.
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
    fn below_floor_and_unversioned_databases_are_rejected_without_changes() {
        for version in [None, Some("0"), Some("31"), Some("invalid")] {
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
            let before = capture(&conn);
            let error = WorkDb::open(path).err().expect("unsupported database must fail");
            let message = format!("{error:#}");
            assert!(
                message.contains("1.0.707") && message.contains("schema 32"),
                "{message}"
            );
            assert!(message.contains(version.unwrap_or("unversioned")), "{message}");
            assert_eq!(capture(&conn), before);
            let value: String = conn
                .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, "keep me");
        }
    }

    #[test]
    fn supported_databases_apply_post_floor_migrations_without_losing_data() {
        // The independent expected schema is identical for every supported version.
        // Pair each step with its migration id. Write the vec in the same
        // name order as the registry so concurrent additions insert at
        // different lines; sort by id at run time for application order.
        let expected = Connection::open_in_memory().unwrap();
        seed_released_schema(&expected);
        expected.execute_batch("CREATE TABLE sentinel (value TEXT)").unwrap();
        expected.execute_batch(migrations::CREATE_LEDGER).unwrap();
        type ExpectedStep = (&'static str, Box<dyn FnOnce(&Connection)>);
        let mut steps: Vec<ExpectedStep> = vec![
            (
                super::super::schema_automation_provenance::MIGRATION_ID,
                Box::new(|c| super::super::schema_automation_provenance::migrate(c).unwrap()),
            ),
            (
                "00000000_0000_v033_postmortem_signals",
                Box::new(|c| project_postmortem::migrate_project_postmortem_signals(c).unwrap()),
            ),
            (
                "00000000_0000_v034_operator_questions",
                Box::new(|c| pr_flow::migrate_operator_questions(c).unwrap()),
            ),
            (
                "00000000_0000_v035_restore_reports",
                Box::new(|c| {
                    c.execute_batch("CREATE TABLE execution_restore_reports (execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE, report TEXT NOT NULL)").unwrap();
                }),
            ),
            (
                "00000000_0000_v037_personas",
                Box::new(|c| personas::migrate(c).unwrap()),
            ),
            (
                "00000000_0000_v038_dispatch_wait_blocker",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE work_executions ADD COLUMN dispatch_wait_blocker_id TEXT")
                        .unwrap();
                }),
            ),
            (
                "00000000_0000_v040_queue_base",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE ci_remediations ADD COLUMN queue_base_sha TEXT")
                        .unwrap();
                }),
            ),
            (
                "00000000_0000_v041_requeue_timestamp",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE ci_remediations ADD COLUMN requeue_enqueued_at INTEGER")
                        .unwrap();
                }),
            ),
            (
                "00000000_0000_v042_guide_updates",
                Box::new(|c| review_guide_jobs::guide_updates::migrate(c).unwrap()),
            ),
            (
                "00000000_0000_v043_recovery_bookmarks",
                Box::new(|c| c.execute_batch(EXECUTION_BOOKMARK_COLUMNS_43).unwrap()),
            ),
            (
                "00000000_0000_v044_pr_url_index",
                Box::new(|c| c.execute_batch(TASKS_PR_URL_INDEX_SQL).unwrap()),
            ),
            (
                "00000000_0000_v045_pr_updated_at",
                Box::new(|c| c.execute_batch(TASKS_PR_UPDATED_AT_45).unwrap()),
            ),
            (
                "00000000_0000_v046_critical_provenance",
                Box::new(|c| c.execute_batch(TASKS_CRITICAL_PROVENANCE_46).unwrap()),
            ),
            (
                "00000000_0000_v047_in_flight_index",
                Box::new(|c| c.execute_batch(IN_FLIGHT_WORKSPACES_INDEX_SQL).unwrap()),
            ),
            (
                "00000000_0000_v048_attention_index",
                Box::new(|c| c.execute_batch(ATTENTION_OPEN_KIND_INDEX_SQL).unwrap()),
            ),
            (
                "00000000_0000_v049_runtime_epoch",
                Box::new(|c| c.execute_batch(BOARD_RUNTIME_EPOCH_49).unwrap()),
            ),
            (
                "00000000_0000_v050_semantic_turn",
                Box::new(|c| c.execute_batch(WORK_RUNS_SEMANTIC_TURN_CONDITION_50).unwrap()),
            ),
            (
                "00000000_0000_v051_ci_failure_identity",
                Box::new(|c| ci_failure_identity::migrate(c).unwrap()),
            ),
            (
                "00000000_0000_v052_progression_neighbourhood",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE work_executions ADD COLUMN progression_neighbourhood TEXT")
                        .unwrap();
                }),
            ),
            (
                "00000000_0000_v053_review_epoch",
                Box::new(|c| c.execute_batch(BOARD_REVIEW_EPOCH_53).unwrap()),
            ),
            (
                "00000000_0000_v054_parent_kind_index",
                Box::new(|c| c.execute_batch(TASKS_PARENT_KIND_INDEX_54).unwrap()),
            ),
            (
                "00000000_0000_v055_verdict_revision_index",
                Box::new(|c| c.execute_batch(VERDICT_REVISION_INDEX_55).unwrap()),
            ),
            (
                "00000000_0000_v056_board_projection",
                Box::new(|c| super::super::board_projection_schema::migrate(c).unwrap()),
            ),
            (
                "00000000_0000_v060_bookmark_prune",
                Box::new(|c| c.execute_batch(EXECUTION_BOOKMARK_PRUNE_COLUMNS_60).unwrap()),
            ),
            (
                super::super::recurring_read_indexes::MIGRATION_ID,
                Box::new(|c| {
                    c.execute_batch(super::super::recurring_read_indexes::INDEXES_SQL)
                        .unwrap();
                }),
            ),
            (
                super::super::recurring_read_indexes::PERIODIC_SWEEP_MIGRATION_ID,
                Box::new(|c| {
                    c.execute_batch(super::super::recurring_read_indexes::PERIODIC_SWEEP_INDEXES_SQL)
                        .unwrap();
                }),
            ),
            (
                super::super::review_guide_sources::RETENTION_INDEXES_MIGRATION_ID,
                Box::new(|c| {
                    super::super::review_guide_sources::migrate_retention_indexes(c).unwrap();
                }),
            ),
            (
                super::super::review_guide_jobs::TERMINAL_OBSERVATIONS_MIGRATION_ID,
                Box::new(|c| {
                    super::super::review_guide_jobs::migrate_terminal_observations(c).unwrap();
                }),
            ),
            (
                cancel_provenance::MIGRATION_ID,
                Box::new(|c| {
                    c.execute_batch(
                        "ALTER TABLE work_executions ADD COLUMN cancel_source TEXT;
                         ALTER TABLE work_executions ADD COLUMN cancel_actor TEXT;
                         ALTER TABLE work_executions ADD COLUMN cancel_reason TEXT;",
                    )
                    .unwrap();
                }),
            ),
            (
                super::super::conflict_mismatch::MIGRATION_ID,
                Box::new(|c| super::super::conflict_mismatch::migrate(c).unwrap()),
            ),
            (
                "20261112_0001_conflict_ladder_outcomes",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE conflict_resolutions ADD COLUMN ladder_outcomes TEXT; ALTER TABLE conflict_resolutions ADD COLUMN ladder_reason TEXT;")
                        .unwrap();
                }),
            ),
            (
                super::super::conflict_deferral::MIGRATION_ID,
                Box::new(|c| super::super::conflict_deferral::migrate(c).unwrap()),
            ),
            (
                super::super::conflict_stop::MIGRATION_ID,
                Box::new(|c| super::super::conflict_stop::migrate(c).unwrap()),
            ),
            (
                "20261029_1430_critical_requests",
                Box::new(|c| super::super::critical_requests::migrate(c).unwrap()),
            ),
            (
                super::super::work_dependencies::cycle::MIGRATION_ID,
                Box::new(|c| super::super::work_dependencies::cycle::migrate(c).unwrap()),
            ),
            (
                execution_bookmarks::HAS_RECOVERY_HEAD_MIGRATION_ID,
                Box::new(|c| execution_bookmarks::migrate_has_recovery_head(c).unwrap()),
            ),
            (
                execution_bookmarks::RETIRE_PRUNE_STATE_MIGRATION_ID,
                Box::new(|c| execution_bookmarks::migrate_retire_prune_state(c).unwrap()),
            ),
            (
                super::super::progression_candidates::EXECUTION_PROVENANCE_MIGRATION_ID,
                Box::new(|c| super::super::progression_candidates::migrate_execution_provenance(c).unwrap()),
            ),
            (
                super::super::wait_diagnostics::MIGRATION_ID,
                Box::new(|c| super::super::wait_diagnostics::migrate(c).unwrap()),
            ),
            (
                execution_wait_history::MIGRATION_ID,
                Box::new(|c| execution_wait_history::migrate(c).unwrap()),
            ),
            (
                "20261029_1900_execution_waiting_human_history",
                Box::new(|c| stuck_report::migrate_wait_history(c).unwrap()),
            ),
            (
                "20261109_0451_explicit_launch_focus",
                Box::new(|c| super::super::dispatch_focus::migrate_explicit_launch(c).unwrap()),
            ),
            (
                super::super::explicit_start_queue::MIGRATION_ID,
                Box::new(|c| super::super::explicit_start_queue::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_hub::RUN_INDEX_MIGRATION_ID,
                Box::new(|c| super::super::spoke_hub::migrate_host_commands_run_idx(c).unwrap()),
            ),
            (
                super::super::host_load_db::MIGRATION_ID,
                Box::new(|c| super::super::host_load_db::migrate(c).unwrap()),
            ),
            (
                super::super::host_timing::MIGRATION_ID,
                Box::new(|c| super::super::host_timing::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_hub::LEGACY_DESTINATION_MIGRATION_ID,
                Box::new(|c| super::super::spoke_hub::migrate_legacy_destinations(c).unwrap()),
            ),
            (
                legacy_store_cleanup::MIGRATION_ID,
                Box::new(|c| legacy_store_cleanup::migrate(c).unwrap()),
            ),
            (
                super::super::merge_blocking::MIGRATION_ID,
                Box::new(|c| super::super::merge_blocking::migrate(c).unwrap()),
            ),
            (
                super::super::github_dequeue_identity::MIGRATION_ID,
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE tasks ADD COLUMN github_dequeue_head_sha TEXT")
                        .unwrap()
                }),
            ),
            (
                super::super::github_dequeue_identity::REVISION_CI_FIX_TARGET_MIGRATION_ID,
                Box::new(|c| super::super::github_dequeue_identity::migrate_revision_ci_fix_target(c).unwrap()),
            ),
            (
                super::super::merge_blocking::QUEUE_DEPARTURES_MIGRATION_ID,
                Box::new(|c| super::super::merge_blocking::migrate_github_queue_departures(c).unwrap()),
            ),
            (
                super::super::merge_blocking::CI_REMEDIATIONS_BOARD_JOURNAL_MIGRATION_ID,
                Box::new(|c| super::super::merge_blocking::migrate_ci_remediations_board_journal(c).unwrap()),
            ),
            (
                merge_evidence::MIGRATION_ID,
                Box::new(|c| merge_evidence::migrate(c).unwrap()),
            ),
            (
                merge_intent_audit::MIGRATION_ID,
                Box::new(|c| merge_intent_audit::migrate(c).unwrap()),
            ),
            (
                merge_intent::DELTA_REVIEW_HOLD_MIGRATION_ID,
                Box::new(|c| merge_intent::migrate_delta_review_hold(c).unwrap()),
            ),
            (
                "20261120_0657_merge_intent_dequeues",
                Box::new(|c| merge_intent::migrate_dequeue_tracking(c).unwrap()),
            ),
            (
                merge_intent::REARM_MIGRATION_ID,
                Box::new(|c| merge_intent::migrate_rearm(c).unwrap()),
            ),
            (
                merge_intent::REVIEW_FIX_HOLD_MIGRATION_ID,
                Box::new(|c| merge_intent::migrate_review_fix_hold(c).unwrap()),
            ),
            (
                merge_intent::CLEAR_DEQUEUE_ON_END_MIGRATION_ID,
                Box::new(|c| merge_intent::migrate_clear_dequeue_on_end(c).unwrap()),
            ),
            (
                "20261209_0251_merge_intent_revision_cause",
                Box::new(|c| merge_intent::migrate_revision_cause(c).unwrap()),
            ),
            (
                merge_intent::MIGRATION_ID,
                Box::new(|c| merge_intent::migrate(c).unwrap()),
            ),
            (
                "20261203_1135_merge_repair_reviews",
                Box::new(|c| super::super::merge_intent_continuation::migrate_review_attempts(c).unwrap()),
            ),
            (
                "20261117_0212_no_op_completion_ready",
                Box::new(|c| {
                    c.execute_batch(
                        "ALTER TABLE worker_proposals ADD COLUMN no_op_completion_ready INTEGER NOT NULL DEFAULT 0",
                    )
                    .unwrap();
                }),
            ),
            (
                super::super::conflict_mismatch::OPERATOR_FORCED_ADMISSION_MIGRATION_ID,
                Box::new(|c| super::super::conflict_mismatch::migrate_operator_forced_admission(c).unwrap()),
            ),
            (
                "20261117_0210_operator_question_dismissal",
                Box::new(|c| pr_flow::question_dismissal::migrate(c).unwrap()),
            ),
            (
                pr_flow::OPERATOR_QUESTION_STUCK_CLASSIFICATION_MIGRATION_ID,
                Box::new(|c| pr_flow::migrate_operator_question_stuck_classification(c).unwrap()),
            ),
            (
                "20261108_2100_parking_cancel_provenance",
                Box::new(|c| super::super::parking_reconcile::migrate_cancel_provenance(c).unwrap()),
            ),
            (
                "20261107_0543_parking_membership",
                Box::new(|c| super::super::parking::migrate_membership(c).unwrap()),
            ),
            (
                super::super::project_postmortem::TASK_CHANGED_TRIGGER_MIGRATION_ID,
                Box::new(|c| super::super::project_postmortem::migrate_task_changed_trigger_project_index(c).unwrap()),
            ),
            (
                family_outcomes::MIGRATION_ID,
                Box::new(|c| family_outcomes::migrate(c).unwrap()),
            ),
            (
                family_outcomes::FIRST_GREEN_MIGRATION_ID,
                Box::new(|c| family_outcomes::migrate_first_green_at(c).unwrap()),
            ),
            (
                "20261109_1930_preserved_archive_cleanup",
                Box::new(|c| preserved_cleanup::migrate_archive_cleanup(c).unwrap()),
            ),
            (
                "20261103_0501_preserved_execution_tip",
                Box::new(|c| preserved_work::migrate(c).unwrap()),
            ),
            (
                super::super::progression_verbs::ACTIONS_MIGRATION_ID,
                Box::new(|c| super::super::progression_verbs::migrate_actions(c).unwrap()),
            ),
            (
                super::super::progression_candidates::VIEWS_MIGRATION_ID,
                Box::new(|c| super::super::progression_candidates::migrate_views_noop(c).unwrap()),
            ),
            (
                super::super::progression_candidates::GRACE_COLUMN_MIGRATION_ID,
                Box::new(|c| super::super::parking_reconcile::migrate(c).unwrap()),
            ),
            (
                super::super::parking_reconcile::MIGRATION_ID,
                Box::new(|c| super::super::parking_reconcile::migrate(c).unwrap()),
            ),
            (
                super::super::progression_ladder::MIGRATION_ID,
                Box::new(|c| super::super::progression_ladder::migrate(c).unwrap()),
            ),
            (
                super::super::progression_network::MIGRATION_ID,
                Box::new(|c| super::super::progression_network::migrate(c).unwrap()),
            ),
            (
                super::super::progression_events::COOLDOWN_EVENT_INDEXES_MIGRATION_ID,
                Box::new(|c| super::super::progression_events::migrate_cooldown_event_indexes(c).unwrap()),
            ),
            (
                "20261110_2300_prompt_confirmation",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE work_runs ADD COLUMN prompt_confirmed INTEGER")
                        .unwrap();
                }),
            ),
            (
                "20261029_0420_sol_selection",
                Box::new(|c| driver_allocation::sol_selection::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_custody::MIGRATION_ID,
                Box::new(|c| super::super::spoke_custody::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_hub::MIGRATION_ID,
                Box::new(|c| super::super::spoke_hub::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_ingress::MIGRATION_ID,
                Box::new(|c| super::super::spoke_ingress::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_projection::MIGRATION_ID,
                Box::new(|c| super::super::spoke_projection::migrate(c).unwrap()),
            ),
            (
                super::super::spoke_projection::TURN_STATE_MIGRATION_ID,
                Box::new(|c| super::super::spoke_projection::migrate_turn_state(c).unwrap()),
            ),
            (
                super::super::spoke_projection::APPLIED_WRITES_MIGRATION_ID,
                Box::new(|c| super::super::spoke_projection::migrate_applied_writes(c).unwrap()),
            ),
            (
                super::super::parking::MIGRATION_ID,
                Box::new(|c| super::super::parking::migrate(c).unwrap()),
            ),
            (
                task_status_audit::MIGRATION_ID,
                Box::new(|c| task_status_audit::migrate(c).unwrap()),
            ),
            (
                task_status_audit::DEFERRED_MIGRATION_ID,
                Box::new(|c| task_status_audit::migrate_deferred(c).unwrap()),
            ),
            (
                task_status_audit::EXECUTION_ABANDON_MIGRATION_ID,
                Box::new(|c| task_status_audit::migrate_execution_abandon(c).unwrap()),
            ),
            (
                task_status_audit::PR_OBSERVATION_MIGRATION_ID,
                Box::new(|c| task_status_audit::migrate_pr_observations(c).unwrap()),
            ),
            (
                super::super::merge_conflict_merging::CONFIRMED_REVISIONS_MIGRATION_ID,
                Box::new(|c| super::super::merge_conflict_merging::migrate_confirmed_revisions(c).unwrap()),
            ),
            (
                super::super::ci_merge_rebase::MIGRATION_ID,
                Box::new(|c| super::super::ci_merge_rebase::migrate(c).unwrap()),
            ),
            (
                super::super::ci_repair_outcomes::MIGRATION_ID,
                Box::new(|c| super::super::ci_repair_outcomes::migrate(c).unwrap()),
            ),
            (
                super::super::ci_repair_outcomes::REVISION_TASK_INDEX_MIGRATION_ID,
                Box::new(|c| super::super::ci_repair_outcomes::migrate_revision_task_index(c).unwrap()),
            ),
            (
                stuck_snapshot::MIGRATION_ID,
                Box::new(|c| stuck_snapshot::migrate(c).unwrap()),
            ),
            (
                super::super::recurring_read_indexes::MERGE_QUEUE_INDEX_MIGRATION_ID,
                Box::new(|c| {
                    super::super::recurring_read_indexes::migrate_merge_queue_index(c).unwrap();
                }),
            ),
            (
                "20261029_0735_work_executions_item_kind_status_finished_idx",
                Box::new(|c| {
                    c.execute_batch(WORK_EXECUTIONS_ITEM_KIND_STATUS_FINISHED_INDEX)
                        .unwrap()
                }),
            ),
            (
                "20261104_1700_workspace_lease_boundary",
                Box::new(|c| preserved_work::migrate_lease_boundary(c).unwrap()),
            ),
            (
                "20261105_1200_workspace_lease_generation",
                Box::new(|c| preserved_work::migrate_lease_generation(c).unwrap()),
            ),
            (
                "20261113_0633_dispatch_failure_history",
                Box::new(|c| pre_start_failure::migrate_dispatch_failure_history(c).unwrap()),
            ),
            (
                "20261127_2230_quota_token_captures",
                Box::new(|c| super::super::quota_token_captures::migrate(c).unwrap()),
            ),
            (
                super::super::quota_token_captures::USAGE_UPDATED_AT_MIGRATION_ID,
                Box::new(|c| super::super::quota_token_captures::migrate_usage_updated_at(c).unwrap()),
            ),
            (
                super::super::driver_quota_history::WINDOWS_MIGRATION_ID,
                Box::new(|c| super::super::driver_quota_history::migrate_windows(c).unwrap()),
            ),
            (
                super::super::driver_quota_history::MIGRATION_ID,
                Box::new(|c| super::super::driver_quota_history::migrate(c).unwrap()),
            ),
            (
                "20261212_0503_driver_quota_window_model_scope",
                Box::new(|c| super::super::driver_quota_history::migrate_window_model_scope(c).unwrap()),
            ),
            (
                super::super::driver_quota_history::SUMMARY_MIGRATION_ID,
                Box::new(|c| super::super::driver_quota_history::migrate_window_summary(c).unwrap()),
            ),
            (
                "20261118_1200_execution_force_launched",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE work_executions ADD COLUMN force_launched INTEGER NOT NULL DEFAULT 0")
                        .unwrap();
                }),
            ),
            (
                super::super::comment_thread_entries::PROPOSED_EDIT_MIGRATION_ID,
                Box::new(|c| super::super::comment_thread_entries::migrate_proposed_edits(c).unwrap()),
            ),
            (
                "20261118_0258_execution_launch_failed",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE work_executions ADD COLUMN launch_failed INTEGER NOT NULL DEFAULT 0")
                        .unwrap();
                }),
            ),
            (
                "20261202_1800_execution_owner_started_at",
                Box::new(|c| {
                    c.execute_batch("ALTER TABLE work_executions ADD COLUMN owner_started_at TEXT")
                        .unwrap();
                }),
            ),
            (
                super::super::auto_stop_notice::MIGRATION_ID,
                Box::new(|c| super::super::auto_stop_notice::migrate(c).unwrap()),
            ),
            (
                "20261118_0918_board_runtime_epoch_run_finished",
                Box::new(|c| super::super::queued_display::migrate(c).unwrap()),
            ),
        ];
        steps.push((
            "20261122_0432_execution_allocation_model",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE execution_driver_decisions ADD COLUMN model TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            super::super::cost_report_db::USAGE_WINDOW_INDEX_MIGRATION_ID,
            Box::new(|c| {
                super::super::cost_report_db::migrate_usage_window_index(c).unwrap();
            }),
        ));
        steps.push((
            super::super::cost_report_db::DURATION_WINDOW_INDEX_MIGRATION_ID,
            Box::new(|c| {
                super::super::cost_report_db::migrate_duration_window_index(c).unwrap();
            }),
        ));
        steps.push((
            super::super::cost_report_db::EXPERIMENT_DURATION_INDEXES_MIGRATION_ID,
            Box::new(|c| {
                super::super::cost_report_db::migrate_experiment_duration_indexes(c).unwrap();
            }),
        ));
        steps.push((
            super::super::recurring_read_indexes::BOARD_RUNTIME_INDEXES_MIGRATION_ID,
            Box::new(|c| {
                super::super::recurring_read_indexes::migrate_board_runtime_indexes(c).unwrap();
            }),
        ));
        steps.push((
            "20261120_1630_run_usage_unavailable",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE work_runs ADD COLUMN usage_unavailable TEXT DEFAULT 'No provider token usage observed'")
                    .unwrap();
            }),
        ));
        steps.push((
            "20261122_0615_execution_superseded_by_pr",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE work_executions ADD COLUMN superseded_by_pr TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            super::super::cost_report_db::OWNER_TASK_MIGRATION_ID,
            Box::new(|c| {
                super::super::cost_report_db::migrate_execution_owner_task(c).unwrap();
            }),
        ));
        steps.push((
            "20261127_2050_execution_experiment_arms",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE work_executions ADD COLUMN experiment_arms TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            "20261203_0643_execution_launch_evidence",
            Box::new(|c| super::super::launch_evidence::migrate(c).unwrap()),
        ));
        steps.push((
            "20261127_2052_run_context_shape",
            Box::new(|c| {
                c.execute_batch(
                    "ALTER TABLE work_runs ADD COLUMN first_call_context_tokens INTEGER;
                     ALTER TABLE work_runs ADD COLUMN first_call_cache_write_tokens INTEGER;
                     ALTER TABLE work_runs ADD COLUMN peak_context_tokens INTEGER;
                     ALTER TABLE work_runs ADD COLUMN compactions INTEGER;",
                )
                .unwrap();
            }),
        ));
        steps.push((
            super::super::run_rows::RUN_TOOL_CLASSES_MIGRATION_ID,
            Box::new(|c| {
                c.execute_batch("ALTER TABLE work_runs ADD COLUMN tool_calls_json TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            "20261127_2200_review_batch_single_reviewer",
            Box::new(|c| {
                c.execute_batch(
                    "ALTER TABLE pr_review_batches ADD COLUMN single_reviewer INTEGER NOT NULL DEFAULT 0;
                     ALTER TABLE pr_review_batches ADD COLUMN delta_rereview_arm TEXT;",
                )
                .unwrap();
            }),
        ));
        steps.push((
            "20261122_0745_operator_question_supersede_close",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE operator_questions ADD COLUMN supersede_close_json TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            super::super::coordinator_usage::MIGRATION_ID,
            Box::new(|c| {
                super::super::coordinator_usage::migrate(c).unwrap();
            }),
        ));
        steps.push((
            "20261127_2215_coordinator_usage_facts",
            Box::new(|c| super::super::coordinator_usage::migrate_facts(c).unwrap()),
        ));
        steps.push((
            "20261127_2305_coordinator_usage_capture_state",
            Box::new(|c| super::super::coordinator_usage::migrate_capture_state(c).unwrap()),
        ));
        steps.push((
            super::super::coordinator_usage::FACTS_TYPED_AND_INDEXES_MIGRATION_ID,
            Box::new(|c| super::super::coordinator_usage::migrate_facts_typed_and_indexes(c).unwrap()),
        ));
        steps.push((
            super::super::finding_dispositions::MIGRATION_ID,
            Box::new(|c| super::super::finding_dispositions::migrate(c).unwrap()),
        ));
        steps.push((
            "20261202_0600_execution_provider_limit_cause",
            Box::new(|c| {
                c.execute_batch(
                    "ALTER TABLE work_executions ADD COLUMN terminal_cause TEXT;
                    ALTER TABLE work_executions ADD COLUMN provider_resume_id TEXT",
                )
                .unwrap();
            }),
        ));
        steps.push((
            "20261201_0300_attention_bound_pr_at_raise",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE work_attention_items ADD COLUMN bound_pr_url_at_raise TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            "20261202_1800_ci_failure_detail",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE ci_remediations ADD COLUMN failure_detail TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            "20261205_1800_ci_granted_attempt",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE ci_remediations ADD COLUMN human_granted INTEGER NOT NULL DEFAULT 0")
                    .unwrap();
            }),
        ));
        steps.push((
            super::super::review_scope_gate::PR_LINKS_MIGRATION_ID,
            Box::new(|c| super::super::review_scope_gate::migrate_review_scope_decision_pr_links(c).unwrap()),
        ));
        steps.push((
            "20261130_1630_review_scope_decisions",
            Box::new(|c| super::super::review_scope_gate::migrate_review_scope_decisions(c).unwrap()),
        ));
        steps.push((
            "20261204_2100_finding_decision_explanations",
            Box::new(|c| super::super::finding_decision::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::finding_confirmation::MIGRATION_ID,
            Box::new(|c| super::super::finding_confirmation::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::coordinator_usage::CONTEXT_EVENTS_MIGRATION_ID,
            Box::new(|c| super::super::coordinator_usage::migrate_context_events(c).unwrap()),
        ));
        steps.push((
            super::super::coordinator_usage::KIND_MIGRATION_ID,
            Box::new(|c| super::super::coordinator_usage::migrate_kind(c).unwrap()),
        ));
        steps.push((
            review_verdicts::HELD_BACK_FINDING_IDS_MIGRATION_ID,
            Box::new(|c| review_verdicts::migrate_held_back_finding_ids(c).unwrap()),
        ));
        steps.push((
            super::super::review_drivers::AGY_REVIEWER_ROLE_MIGRATION_ID,
            Box::new(|c| super::super::review_drivers::migrate_agy_reviewer_role(c).unwrap()),
        ));
        steps.push((
            super::super::question_dedup::MIGRATION_ID,
            Box::new(|c| super::super::question_dedup::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::recurring_read_indexes::WORK_RUNS_CREATED_AT_INDEX_MIGRATION_ID,
            Box::new(|c| {
                super::super::recurring_read_indexes::migrate_work_runs_created_at_index(c).unwrap();
            }),
        ));
        steps.push((
            "20261203_0721_pr_head_observation_generation",
            Box::new(|c| {
                c.execute_batch(
                    "ALTER TABLE tasks ADD COLUMN pr_head_observation_generation INTEGER NOT NULL DEFAULT 0;
                    CREATE TRIGGER IF NOT EXISTS tasks_pr_head_observation_generation
                    AFTER UPDATE OF pr_head_sha, ci_required_state, pr_status_observed_at ON tasks
                    BEGIN
                        UPDATE tasks SET pr_head_observation_generation = pr_head_observation_generation + 1
                        WHERE id = NEW.id;
                    END;",
                )
                .unwrap();
            }),
        ));
        steps.push((
            super::super::execution_launch_config::RUN_EXPERIMENT_MATCHES_MIGRATION_ID,
            Box::new(|c| super::super::execution_launch_config::migrate_run_experiment_matches(c).unwrap()),
        ));
        steps.push((
            "20261203_0516_operator_question_promotion_notifications",
            Box::new(|c| super::super::question_dedup::migrate_promotion_notifications(c).unwrap()),
        ));
        steps.push((
            super::super::schema_provider_credits::MIGRATION_ID,
            Box::new(|c| super::super::schema_provider_credits::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::schema_gatekeeper::MIGRATION_ID,
            Box::new(|c| super::super::schema_gatekeeper::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::conflict_stop::DECLARED_BLOCKER_MIGRATION_ID,
            Box::new(|c| super::super::conflict_stop::migrate_declared_blocker(c).unwrap()),
        ));
        steps.push((
            super::super::schema_gatekeeper::EVALUATION_ATTEMPTS_MIGRATION_ID,
            Box::new(|c| super::super::schema_gatekeeper::migrate_evaluation_attempts(c).unwrap()),
        ));
        steps.push((
            super::super::schema_gatekeeper_guard::MIGRATION_ID,
            Box::new(|c| super::super::schema_gatekeeper_guard::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::attentions::lifecycle::MIGRATION_ID,
            Box::new(|c| super::super::attentions::lifecycle::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::auto_merge_migration::MIGRATION_ID,
            Box::new(|c| super::super::auto_merge_migration::migrate(c).unwrap()),
        ));
        steps.push((
            "20261209_0145_auto_merge_decision_guards",
            Box::new(|c| super::super::auto_merge_migration::migrate_decision_guards(c).unwrap()),
        ));
        steps.push((
            super::super::attentions::ANSWER_ACTOR_MIGRATION_ID,
            Box::new(|c| super::super::attentions::migrate_answer_actor(c).unwrap()),
        ));
        steps.push((
            super::super::review_batch_quota::MIGRATION_ID,
            Box::new(|c| super::super::review_batch_quota::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::ci_failure_classifications::MIGRATION_ID,
            Box::new(|c| super::super::ci_failure_classifications::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::ci_coordinator_judgement::MIGRATION_ID,
            Box::new(|c| super::super::ci_coordinator_judgement::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::bg_coordinator::MIGRATION_ID,
            Box::new(|c| super::super::bg_coordinator::migrate(c).unwrap()),
        ));
        steps.push((
            "20261204_2310_preserve_gatekeeper_questions",
            Box::new(|c| super::super::schema_gatekeeper::migrate_preserve_questions(c).unwrap()),
        ));
        steps.push((
            super::super::finding_identity::MIGRATION_ID,
            Box::new(|c| super::super::finding_identity::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::execution_guardrails::MIGRATION_ID,
            Box::new(|c| super::super::execution_guardrails::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::schema_gatekeeper_withdrawal::MIGRATION_ID,
            Box::new(|c| super::super::schema_gatekeeper_withdrawal::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::schema_gatekeeper::FOLLOWUP_PROPOSALS_TRIGGER_MIGRATION_ID,
            Box::new(|c| super::super::schema_gatekeeper::migrate_followup_proposals_trigger(c).unwrap()),
        ));
        steps.push((
            super::super::schema_gatekeeper::FOLLOWUP_MATERIALIZATIONS_MIGRATION_ID,
            Box::new(|c| super::super::schema_gatekeeper::migrate_followup_materializations(c).unwrap()),
        ));
        steps.push((
            "20261209_2320_prerequisite_decision_state",
            Box::new(|c| super::super::prerequisite_decisions::migrate(c).unwrap()),
        ));
        steps.push((
            "20261210_0817_board_doc_pointer_index",
            Box::new(|c| {
                c.execute_batch(
                    "CREATE INDEX idx_tasks_board_doc_pointer ON tasks(product_id, id)
                     WHERE doc_path IS NOT NULL",
                )
                .unwrap();
            }),
        ));
        steps.push((
            super::super::project_plans::MIGRATION_ID,
            Box::new(|c| super::super::project_plans::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::project_plans::EDITORIAL_REVIEW_MIGRATION_ID,
            Box::new(|c| super::super::project_plans::migrate_editorial_review(c).unwrap()),
        ));
        steps.push((
            super::super::project_plans::REVIEW_ATTEMPTS_MIGRATION_ID,
            Box::new(|c| super::super::project_plans::migrate_review_attempts(c).unwrap()),
        ));
        steps.push((
            super::super::execution_launch_config::EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID,
            Box::new(|c| {
                super::super::execution_launch_config::migrate_execution_and_coordinator_effort(c).unwrap();
            }),
        ));
        steps.push((
            super::super::turn_timing::MIGRATION_ID,
            Box::new(|c| super::super::turn_timing::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::file_count_allowance::MIGRATION_ID,
            Box::new(|c| super::super::file_count_allowance::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::deferred_scope_triage::MIGRATION_ID,
            Box::new(|c| super::super::deferred_scope_triage::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::deferred_scope_owner_gate::MIGRATION_ID,
            Box::new(|c| super::super::deferred_scope_owner_gate::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::candidate_review::MIGRATION_ID,
            Box::new(|c| super::super::candidate_review::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::origin_gaps::MIGRATION_ID,
            Box::new(|c| super::super::origin_gaps::migrate(c).unwrap()),
        ));
        steps.push((
            candidate_tasks::MIGRATION_ID,
            Box::new(|c| candidate_tasks::migrate(c).unwrap()),
        ));
        steps.push((
            candidate_closures::MIGRATION_ID,
            Box::new(|c| candidate_closures::migrate(c).unwrap()),
        ));
        steps.push((
            "20261130_1958_post_start_streak_state",
            Box::new(|c| super::super::post_start_streak::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::merge_retry::MIGRATION_ID,
            Box::new(|c| super::super::merge_retry::migrate(c).unwrap()),
        ));
        steps.push((
            super::super::auto_merge_migration::REVISION_HOLD_MIGRATION_ID,
            Box::new(|c| super::super::auto_merge_migration::migrate_revision_hold(c).unwrap()),
        ));
        steps.push((
            "20261214_0125_ci_observed_head_sha",
            Box::new(|c| {
                c.execute_batch("ALTER TABLE tasks ADD COLUMN ci_observed_head_sha TEXT")
                    .unwrap();
            }),
        ));
        steps.push((
            super::super::ci_main_red_wait::MIGRATION_ID,
            Box::new(|c| super::super::ci_main_red_wait::migrate(c).unwrap()),
        ));
        steps.sort_by_key(|(id, _)| *id);
        for (_, apply) in steps {
            apply(&expected);
        }
        // Matching WorkDb::init: the views registry entry is a no-op so later
        // table rebuilds cannot fail while the views exist. Recreate them after
        // every schema step.
        super::super::progression_candidates::migrate_views(&expected).unwrap();
        let before = capture(&expected);
        drop(expected);
        let upgrade = |version: i32| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("supported.db");
            copy_floor_schema(&path);
            let conn = Connection::open(&path).unwrap();
            // Preparing historical input is fixture work, not the upgrade under test.
            conn.execute_batch("BEGIN").unwrap();
            // Construct an existing DB from the independent released-chain
            // golden, rather than opening through the implementation under test.
            if version >= 33 {
                project_postmortem::migrate_project_postmortem_signals(&conn).unwrap();
            }
            if version >= 34 {
                pr_flow::migrate_operator_questions(&conn).unwrap();
            }
            if version >= 35 {
                conn.execute_batch("CREATE TABLE execution_restore_reports (execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE, report TEXT NOT NULL)").unwrap();
                conn.execute_batch(
                    "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                     VALUES ('restored-execution', 'work', 'chore_implementation', 'completed', 'repo', '2026-01-01');
                     INSERT INTO execution_restore_reports VALUES ('restored-execution', 'retained report');",
                )
                .unwrap();
            }
            if version >= 37 {
                personas::migrate(&conn).unwrap();
            }
            if version >= 38 {
                conn.execute_batch("ALTER TABLE work_executions ADD COLUMN dispatch_wait_blocker_id TEXT")
                    .unwrap();
            }
            if version >= 40 {
                conn.execute_batch("ALTER TABLE ci_remediations ADD COLUMN queue_base_sha TEXT")
                    .unwrap();
            }
            if version >= 41 {
                conn.execute_batch("ALTER TABLE ci_remediations ADD COLUMN requeue_enqueued_at INTEGER")
                    .unwrap();
            }
            if version >= 42 {
                review_guide_jobs::guide_updates::migrate(&conn).unwrap();
            }
            if version >= 43 {
                conn.execute_batch(EXECUTION_BOOKMARK_COLUMNS_43).unwrap();
            }
            if version >= 44 {
                conn.execute_batch(TASKS_PR_URL_INDEX_SQL).unwrap();
            }
            if version >= 45 {
                conn.execute_batch(TASKS_PR_UPDATED_AT_45).unwrap();
            }
            if version >= 46 {
                conn.execute_batch(TASKS_CRITICAL_PROVENANCE_46).unwrap();
            }
            if version >= 47 {
                conn.execute_batch(IN_FLIGHT_WORKSPACES_INDEX_SQL).unwrap();
            }
            if version >= 48 {
                conn.execute_batch(ATTENTION_OPEN_KIND_INDEX_SQL).unwrap();
            }
            if version >= 49 {
                conn.execute_batch(BOARD_RUNTIME_EPOCH_49).unwrap();
            }
            if version >= 50 {
                conn.execute_batch(WORK_RUNS_SEMANTIC_TURN_CONDITION_50).unwrap();
            }
            if version >= 51 {
                ci_failure_identity::migrate(&conn).unwrap();
            }
            if version >= 52 {
                conn.execute_batch("ALTER TABLE work_executions ADD COLUMN progression_neighbourhood TEXT")
                    .unwrap();
            }
            if version >= 53 {
                conn.execute_batch(BOARD_REVIEW_EPOCH_53).unwrap();
            }
            if version >= 54 {
                conn.execute_batch(TASKS_PARENT_KIND_INDEX_54).unwrap();
            }
            if version >= 55 {
                conn.execute_batch(VERDICT_REVISION_INDEX_55).unwrap();
            }
            if version >= 56 {
                super::super::board_projection_schema::migrate(&conn).unwrap();
            }
            if version >= 60 {
                conn.execute_batch(EXECUTION_BOOKMARK_PRUNE_COLUMNS_60).unwrap();
            }
            conn.execute(
                "INSERT INTO metadata VALUES ('schema_version', ?1)",
                [version.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO metadata VALUES (?1, '1700000000')",
                [review_verdicts::PR_REVIEW_VERDICTS_SINCE_METADATA_KEY],
            )
            .unwrap();
            conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep me');")
                .unwrap();
            conn.execute_batch("COMMIT").unwrap();
            drop(conn);
            for _ in 0..2 {
                let db = WorkDb::open(path.clone()).unwrap();
                let conn = db.connect().unwrap();
                assert_eq!(capture(&conn), before);
                if version >= 35 {
                    let report: String = conn
                        .query_row(
                            "SELECT report FROM execution_restore_reports WHERE execution_id = 'restored-execution'",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(report, "retained report");
                }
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
        };
        // Every version upgrades a database of its own, so none waits on another.
        let upgrade = &upgrade;
        std::thread::scope(|scope| {
            for version in 32..=60 {
                scope.spawn(move || upgrade(version));
            }
        });
    }

    #[test]
    fn incomplete_version_32_is_rejected_without_changes() {
        for (remove, missing) in [
            (
                "ALTER TABLE work_executions DROP COLUMN last_error",
                "column work_executions.last_error",
            ),
            ("DROP TABLE execution_bookmarks", "table execution_bookmarks"),
            (
                "DROP INDEX answer_agent_runs_by_comment",
                "index answer_agent_runs_by_comment",
            ),
            (
                "DROP TRIGGER immutable_guide_comment_context",
                "trigger immutable_guide_comment_context",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("incomplete.db");
            let conn = Connection::open(&path).unwrap();
            seed_released_schema(&conn);
            conn.execute_batch(
                "INSERT INTO metadata VALUES ('schema_version', '32');
                 CREATE TABLE sentinel (value TEXT);
                 INSERT INTO sentinel VALUES ('keep me');",
            )
            .unwrap();
            conn.execute_batch(remove).unwrap();
            let before = capture(&conn);
            let error = WorkDb::open(path).err().expect("incomplete floor must fail");
            let message = format!("{error:#}");
            for expected in [
                "database schema version 32",
                "compatibility floor",
                "Boss 1.0.707",
                "schema 32",
                missing,
            ] {
                assert!(message.contains(expected), "{message}");
            }
            assert_eq!(capture(&conn), before);
            let value: String = conn
                .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, "keep me");
            let version: String = conn
                .query_row("SELECT value FROM metadata WHERE key = 'schema_version'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(version, "32");
            let hosts: i64 = conn
                .query_row("SELECT COUNT(*) FROM hosts", [], |row| row.get(0))
                .unwrap();
            assert_eq!(hosts, 0, "rejection must precede local-host initialization");
        }
    }

    fn copy_floor_schema(path: &std::path::Path) {
        static TEMPLATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = TEMPLATE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let conn = Connection::open(dir.path().join("floor.db")).unwrap();
            seed_released_schema(&conn);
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
        for (_, _, _, sql) in objects {
            if let Some(sql) = sql {
                conn.execute_batch(&sql).unwrap();
            }
        }
    }

    // Captured from the released chain, never from baseline::SQL.
    const RELEASED_SCHEMA: &str = r###"["index", "answer_agent_runs_by_comment", "answer_agent_runs", "CREATE INDEX answer_agent_runs_by_comment\n             ON answer_agent_runs(comment_id, created_at)"]
["index", "answer_agent_runs_by_execution", "answer_agent_runs", "CREATE INDEX answer_agent_runs_by_execution ON answer_agent_runs(execution_id)"]
["index", "attention_groups_grouping_key_idx", "attention_groups", "CREATE UNIQUE INDEX attention_groups_grouping_key_idx\n             ON attention_groups(grouping_key, generation)"]
["index", "attention_groups_product_short_id_idx", "attention_groups", "CREATE UNIQUE INDEX attention_groups_product_short_id_idx\n             ON attention_groups(product_id, short_id)\n             WHERE short_id IS NOT NULL"]
["index", "attention_groups_product_state_idx", "attention_groups", "CREATE INDEX attention_groups_product_state_idx\n             ON attention_groups(product_id, state, created_at)"]
["index", "attention_merges_canonical_idx", "attention_merges", "CREATE INDEX attention_merges_canonical_idx\n             ON attention_merges(canonical_attention_id, created_at)\n             WHERE canonical_attention_id IS NOT NULL"]
["index", "attention_merges_pair_uq", "attention_merges", "CREATE UNIQUE INDEX attention_merges_pair_uq\n             ON attention_merges(canonical_attention_id, duplicate_attention_id)\n             WHERE duplicate_attention_id IS NOT NULL"]
["index", "attention_merges_work_item_idx", "attention_merges", "CREATE INDEX attention_merges_work_item_idx\n             ON attention_merges(canonical_work_item_id, created_at)\n             WHERE canonical_work_item_id IS NOT NULL"]
["index", "attentions_group_idx", "attentions", "CREATE INDEX attentions_group_idx\n             ON attentions(group_id, ordinal)"]
["index", "automation_dedup_suppressions_by_automation_idx", "automation_dedup_suppressions", "CREATE INDEX automation_dedup_suppressions_by_automation_idx\n             ON automation_dedup_suppressions(automation_id, created_at)"]
["index", "automation_runs_by_automation_idx", "automation_runs", "CREATE INDEX automation_runs_by_automation_idx\n             ON automation_runs(automation_id, scheduled_for)"]
["index", "automations_due_idx", "automations", "CREATE INDEX automations_due_idx\n             ON automations(enabled, next_due_at)"]
["index", "automations_product_short_id_idx", "automations", "CREATE UNIQUE INDEX automations_product_short_id_idx\n             ON automations(product_id, short_id) WHERE short_id IS NOT NULL"]
["index", "boothby_actions_by_pass", "boothby_actions", "CREATE UNIQUE INDEX boothby_actions_by_pass\n             ON boothby_actions(pass_id, seq)"]
["index", "boothby_actions_by_target", "boothby_actions", "CREATE INDEX boothby_actions_by_target\n             ON boothby_actions(target_kind, target_id)"]
["index", "boothby_findings_status_idx", "boothby_findings", "CREATE INDEX boothby_findings_status_idx\n             ON boothby_findings(status, last_seen DESC)"]
["index", "boothby_passes_single_open_idx", "boothby_passes", "CREATE UNIQUE INDEX boothby_passes_single_open_idx\n             ON boothby_passes((1))\n             WHERE finished_at IS NULL"]
["index", "boothby_passes_started_idx", "boothby_passes", "CREATE INDEX boothby_passes_started_idx\n             ON boothby_passes(started_at DESC)"]
["index", "ci_remediations_product_idx", "ci_remediations", "CREATE INDEX ci_remediations_product_idx\n             ON ci_remediations(product_id)"]
["index", "ci_remediations_status_idx", "ci_remediations", "CREATE INDEX ci_remediations_status_idx\n             ON ci_remediations(status)"]
["index", "ci_remediations_work_item_idx", "ci_remediations", "CREATE INDEX ci_remediations_work_item_idx\n             ON ci_remediations(work_item_id)"]
["index", "comment_thread_entries_by_comment", "comment_thread_entries", "CREATE INDEX comment_thread_entries_by_comment\n             ON comment_thread_entries(comment_id, created_at)"]
["index", "conflict_resolutions_product_idx", "conflict_resolutions", "CREATE INDEX conflict_resolutions_product_idx\n             ON conflict_resolutions(product_id)"]
["index", "conflict_resolutions_status_idx", "conflict_resolutions", "CREATE INDEX conflict_resolutions_status_idx\n             ON conflict_resolutions(status)"]
["index", "conflict_resolutions_work_item_idx", "conflict_resolutions", "CREATE INDEX conflict_resolutions_work_item_idx\n             ON conflict_resolutions(work_item_id)"]
["index", "effort_escalations_product_idx", "effort_escalations", "CREATE INDEX effort_escalations_product_idx\n             ON effort_escalations(product_id, created_at)"]
["index", "effort_escalations_work_item_idx", "effort_escalations", "CREATE INDEX effort_escalations_work_item_idx\n             ON effort_escalations(work_item_id)"]
["index", "execution_driver_decisions_work_item_idx", "execution_driver_decisions", "CREATE INDEX execution_driver_decisions_work_item_idx\n             ON execution_driver_decisions(work_item_id)"]
["index", "github_api_calls_caller_idx", "github_api_calls", "CREATE INDEX github_api_calls_caller_idx\n             ON github_api_calls(caller, started_at_ms)"]
["index", "github_api_calls_started_idx", "github_api_calls", "CREATE INDEX github_api_calls_started_idx\n             ON github_api_calls(started_at_ms)"]
["index", "github_merge_intents_active_work_item_idx", "github_merge_intents", "CREATE UNIQUE INDEX github_merge_intents_active_work_item_idx\n             ON github_merge_intents(work_item_id)\n             WHERE status = 'active'"]
["index", "github_merge_intents_pr_head_idx", "github_merge_intents", "CREATE INDEX github_merge_intents_pr_head_idx\n             ON github_merge_intents(pr_url, head_sha)\n             WHERE status = 'active'"]
["index", "guide_comment_outcomes_by_task", "guide_comment_outcomes", "CREATE INDEX guide_comment_outcomes_by_task\n             ON guide_comment_outcomes(revise_task_id)"]
["index", "ideas_product_short_id_idx", "ideas", "CREATE UNIQUE INDEX ideas_product_short_id_idx\n             ON ideas(product_id, short_id) WHERE short_id IS NOT NULL"]
["index", "ideas_product_status_idx", "ideas", "CREATE INDEX ideas_product_status_idx\n             ON ideas(product_id, status, created_at)"]
["index", "idx_editorial_actions_product", "editorial_actions", "CREATE INDEX idx_editorial_actions_product\n             ON editorial_actions(product_id, created_at DESC)"]
["index", "idx_tasks_parent_task_id", "tasks", "CREATE INDEX idx_tasks_parent_task_id\n        ON tasks(parent_task_id)"]
["index", "magic_wand_dispatches_by_comment", "magic_wand_dispatches", "CREATE INDEX magic_wand_dispatches_by_comment\n             ON magic_wand_dispatches(comment_id, created_at)"]
["index", "planner_runs_one_per_project", "planner_runs", "CREATE UNIQUE INDEX planner_runs_one_per_project\n             ON planner_runs(project_id)\n             WHERE outcome IN ('running','staged','applied')"]
["index", "planner_runs_project_idx", "planner_runs", "CREATE INDEX planner_runs_project_idx\n             ON planner_runs(project_id, created_at)"]
["index", "pr_review_batch_members_batch_idx", "pr_review_batch_members", "CREATE INDEX pr_review_batch_members_batch_idx\n             ON pr_review_batch_members(batch_id, role, attempt)"]
["index", "pr_review_batches_cycle_root_idx", "pr_review_batches", "CREATE INDEX pr_review_batches_cycle_root_idx\n                 ON pr_review_batches(cycle_root_id, created_at)"]
["index", "pr_review_guide_attempts_comparison_idx", "pr_review_guide_attempts", "CREATE INDEX pr_review_guide_attempts_comparison_idx\n            ON pr_review_guide_attempts(comparison_id, created_at DESC)"]
["index", "pr_review_guide_attempts_execution_idx", "pr_review_guide_attempts", "CREATE INDEX pr_review_guide_attempts_execution_idx\n            ON pr_review_guide_attempts(execution_id) WHERE execution_id IS NOT NULL"]
["index", "pr_review_guide_attempts_idempotency_idx", "pr_review_guide_attempts", "CREATE UNIQUE INDEX pr_review_guide_attempts_idempotency_idx\n            ON pr_review_guide_attempts(series_id, idempotency_token)\n            WHERE idempotency_token IS NOT NULL"]
["index", "pr_review_guide_attempts_one_live_series", "pr_review_guide_attempts", "CREATE UNIQUE INDEX pr_review_guide_attempts_one_live_series\n           ON pr_review_guide_attempts(series_id) WHERE status IN ('queued', 'running')"]
["index", "pr_review_guide_attempts_series_idx", "pr_review_guide_attempts", "CREATE INDEX pr_review_guide_attempts_series_idx\n            ON pr_review_guide_attempts(series_id, request_epoch DESC)"]
["index", "pr_review_guide_source_comparisons_series_sequence_idx", "pr_review_guide_source_comparisons", "CREATE INDEX pr_review_guide_source_comparisons_series_sequence_idx\n            ON pr_review_guide_source_comparisons(series_id, observation_sequence DESC, captured_at DESC)"]
["index", "pr_review_guide_source_series_observation_idx", "pr_review_guide_source_series", "CREATE INDEX pr_review_guide_source_series_observation_idx\n            ON pr_review_guide_source_series(root_task_id, latest_observation_sequence DESC, id DESC)"]
["index", "pr_review_guide_versions_series_idx", "pr_review_guide_versions", "CREATE INDEX pr_review_guide_versions_series_idx\n            ON pr_review_guide_versions(series_id, generated_at DESC)"]
["index", "pr_review_verdicts_batch_id_uidx", "pr_review_verdicts", "CREATE UNIQUE INDEX pr_review_verdicts_batch_id_uidx\n             ON pr_review_verdicts(batch_id) WHERE batch_id IS NOT NULL"]
["index", "pr_review_verdicts_execution_idx", "pr_review_verdicts", "CREATE INDEX pr_review_verdicts_execution_idx\n             ON pr_review_verdicts(execution_id)"]
["index", "pr_review_verdicts_proposal_id_uidx", "pr_review_verdicts", "CREATE UNIQUE INDEX pr_review_verdicts_proposal_id_uidx\n             ON pr_review_verdicts(proposal_id) WHERE proposal_id IS NOT NULL"]
["index", "pr_review_verdicts_work_item_idx", "pr_review_verdicts", "CREATE INDEX pr_review_verdicts_work_item_idx\n             ON pr_review_verdicts(work_item_id, created_at)"]
["index", "product_decisions_product_short_id_idx", "product_decisions", "CREATE UNIQUE INDEX product_decisions_product_short_id_idx\n             ON product_decisions(product_id, short_id) WHERE short_id IS NOT NULL"]
["index", "product_decisions_product_status_idx", "product_decisions", "CREATE INDEX product_decisions_product_status_idx\n             ON product_decisions(product_id, status, created_at)"]
["index", "project_property_audit_project_idx", "project_property_audit", "CREATE INDEX project_property_audit_project_idx\n                ON project_property_audit(project_id, changed_at)"]
["index", "projects_product_short_id_idx", "projects", "CREATE UNIQUE INDEX projects_product_short_id_idx\n        ON projects(product_id, short_id) WHERE short_id IS NOT NULL"]
["index", "projects_product_slug_idx", "projects", "CREATE UNIQUE INDEX projects_product_slug_idx\n        ON projects(product_id, slug)"]
["index", "sqlite_autoindex_answer_agent_runs_1", "answer_agent_runs", null]
["index", "sqlite_autoindex_attention_group_short_id_sequences_1", "attention_group_short_id_sequences", null]
["index", "sqlite_autoindex_attention_groups_1", "attention_groups", null]
["index", "sqlite_autoindex_attention_merges_1", "attention_merges", null]
["index", "sqlite_autoindex_attentions_1", "attentions", null]
["index", "sqlite_autoindex_automation_dedup_suppressions_1", "automation_dedup_suppressions", null]
["index", "sqlite_autoindex_automation_runs_1", "automation_runs", null]
["index", "sqlite_autoindex_automation_short_id_sequences_1", "automation_short_id_sequences", null]
["index", "sqlite_autoindex_automations_1", "automations", null]
["index", "sqlite_autoindex_boothby_actions_1", "boothby_actions", null]
["index", "sqlite_autoindex_boothby_cursors_1", "boothby_cursors", null]
["index", "sqlite_autoindex_boothby_findings_1", "boothby_findings", null]
["index", "sqlite_autoindex_boothby_findings_2", "boothby_findings", null]
["index", "sqlite_autoindex_boothby_passes_1", "boothby_passes", null]
["index", "sqlite_autoindex_ci_failure_suppressions_1", "ci_failure_suppressions", null]
["index", "sqlite_autoindex_ci_inflight_observations_1", "ci_inflight_observations", null]
["index", "sqlite_autoindex_ci_remediations_1", "ci_remediations", null]
["index", "sqlite_autoindex_ci_remediations_2", "ci_remediations", null]
["index", "sqlite_autoindex_comment_thread_entries_1", "comment_thread_entries", null]
["index", "sqlite_autoindex_conflict_resolutions_1", "conflict_resolutions", null]
["index", "sqlite_autoindex_conflict_resolutions_2", "conflict_resolutions", null]
["index", "sqlite_autoindex_decision_short_id_sequences_1", "decision_short_id_sequences", null]
["index", "sqlite_autoindex_effort_escalations_1", "effort_escalations", null]
["index", "sqlite_autoindex_execution_bookmarks_1", "execution_bookmarks", null]
["index", "sqlite_autoindex_execution_driver_decisions_1", "execution_driver_decisions", null]
["index", "sqlite_autoindex_github_merge_intents_1", "github_merge_intents", null]
["index", "sqlite_autoindex_guide_comment_outcomes_1", "guide_comment_outcomes", null]
["index", "sqlite_autoindex_host_capabilities_1", "host_capabilities", null]
["index", "sqlite_autoindex_hosts_1", "hosts", null]
["index", "sqlite_autoindex_idea_short_id_sequences_1", "idea_short_id_sequences", null]
["index", "sqlite_autoindex_ideas_1", "ideas", null]
["index", "sqlite_autoindex_magic_wand_dispatches_1", "magic_wand_dispatches", null]
["index", "sqlite_autoindex_metadata_1", "metadata", null]
["index", "sqlite_autoindex_metrics_counter_1", "metrics_counter", null]
["index", "sqlite_autoindex_metrics_gauge_1", "metrics_gauge", null]
["index", "sqlite_autoindex_pane_summaries_1", "pane_summaries", null]
["index", "sqlite_autoindex_planner_runs_1", "planner_runs", null]
["index", "sqlite_autoindex_pr_review_batch_members_1", "pr_review_batch_members", null]
["index", "sqlite_autoindex_pr_review_batch_members_2", "pr_review_batch_members", null]
["index", "sqlite_autoindex_pr_review_batch_members_3", "pr_review_batch_members", null]
["index", "sqlite_autoindex_pr_review_batches_1", "pr_review_batches", null]
["index", "sqlite_autoindex_pr_review_batches_2", "pr_review_batches", null]
["index", "sqlite_autoindex_pr_review_guide_attempts_1", "pr_review_guide_attempts", null]
["index", "sqlite_autoindex_pr_review_guide_request_tokens_1", "pr_review_guide_request_tokens", null]
["index", "sqlite_autoindex_pr_review_guide_source_comparisons_1", "pr_review_guide_source_comparisons", null]
["index", "sqlite_autoindex_pr_review_guide_source_comparisons_2", "pr_review_guide_source_comparisons", null]
["index", "sqlite_autoindex_pr_review_guide_source_series_1", "pr_review_guide_source_series", null]
["index", "sqlite_autoindex_pr_review_guide_source_series_2", "pr_review_guide_source_series", null]
["index", "sqlite_autoindex_pr_review_guide_versions_1", "pr_review_guide_versions", null]
["index", "sqlite_autoindex_pr_review_verdicts_1", "pr_review_verdicts", null]
["index", "sqlite_autoindex_product_decisions_1", "product_decisions", null]
["index", "sqlite_autoindex_products_1", "products", null]
["index", "sqlite_autoindex_products_2", "products", null]
["index", "sqlite_autoindex_project_property_audit_1", "project_property_audit", null]
["index", "sqlite_autoindex_projects_1", "projects", null]
["index", "sqlite_autoindex_short_id_sequences_1", "short_id_sequences", null]
["index", "sqlite_autoindex_task_blocked_signals_1", "task_blocked_signals", null]
["index", "sqlite_autoindex_task_targets_1", "task_targets", null]
["index", "sqlite_autoindex_tasks_1", "tasks", null]
["index", "sqlite_autoindex_trunk_merge_intents_1", "trunk_merge_intents", null]
["index", "sqlite_autoindex_work_attachments_1", "work_attachments", null]
["index", "sqlite_autoindex_work_attachments_2", "work_attachments", null]
["index", "sqlite_autoindex_work_attention_items_1", "work_attention_items", null]
["index", "sqlite_autoindex_work_capability_requirements_1", "work_capability_requirements", null]
["index", "sqlite_autoindex_work_comments_1", "work_comments", null]
["index", "sqlite_autoindex_work_executions_1", "work_executions", null]
["index", "sqlite_autoindex_work_item_dependencies_1", "work_item_dependencies", null]
["index", "sqlite_autoindex_work_runs_1", "work_runs", null]
["index", "sqlite_autoindex_worker_proposals_1", "worker_proposals", null]
["index", "sqlite_autoindex_worker_proposals_2", "worker_proposals", null]
["index", "task_blocked_signals_active_idx", "task_blocked_signals", "CREATE INDEX task_blocked_signals_active_idx\n             ON task_blocked_signals(work_item_id, reason)\n             WHERE cleared_at IS NULL"]
["index", "task_targets_kind_value_idx", "task_targets", "CREATE INDEX task_targets_kind_value_idx\n             ON task_targets(kind, value)"]
["index", "task_targets_task_id_idx", "task_targets", "CREATE INDEX task_targets_task_id_idx\n             ON task_targets(task_id)"]
["index", "tasks_external_ref_bound_uniq", "tasks", "CREATE UNIQUE INDEX tasks_external_ref_bound_uniq\n        ON tasks (external_ref_kind, external_ref_canonical_id)\n        WHERE external_ref_canonical_id IS NOT NULL\n          AND external_ref_unbound_at  IS NULL\n          AND deleted_at               IS NULL"]
["index", "tasks_external_ref_idx", "tasks", "CREATE INDEX tasks_external_ref_idx\n        ON tasks (external_ref_kind, external_ref_canonical_id)\n        WHERE external_ref_canonical_id IS NOT NULL"]
["index", "tasks_product_idx", "tasks", "CREATE INDEX tasks_product_idx\n        ON tasks(product_id, kind, deleted_at)"]
["index", "tasks_product_short_id_idx", "tasks", "CREATE UNIQUE INDEX tasks_product_short_id_idx\n        ON tasks(product_id, short_id) WHERE short_id IS NOT NULL"]
["index", "tasks_project_idx", "tasks", "CREATE INDEX tasks_project_idx\n        ON tasks(project_id, deleted_at, ordinal)"]
["index", "tasks_repo_idx", "tasks", "CREATE INDEX tasks_repo_idx\n        ON tasks(repo_remote_url, deleted_at) WHERE repo_remote_url IS NOT NULL"]
["index", "tasks_source_automation_idx", "tasks", "CREATE INDEX tasks_source_automation_idx\n        ON tasks(source_automation_id, status) WHERE source_automation_id IS NOT NULL"]
["index", "trunk_merge_intents_active_work_item_idx", "trunk_merge_intents", "CREATE UNIQUE INDEX trunk_merge_intents_active_work_item_idx\n             ON trunk_merge_intents(work_item_id)\n             WHERE status = 'active'"]
["index", "trunk_merge_intents_adopted_episode_idx", "trunk_merge_intents", "CREATE INDEX trunk_merge_intents_adopted_episode_idx\n             ON trunk_merge_intents(work_item_id, adopted_at_head_sha, adopted_at_check_completed_at)"]
["index", "trunk_merge_intents_status_idx", "trunk_merge_intents", "CREATE INDEX trunk_merge_intents_status_idx\n             ON trunk_merge_intents(status)"]
["index", "trunk_merge_intents_work_item_idx", "trunk_merge_intents", "CREATE INDEX trunk_merge_intents_work_item_idx\n             ON trunk_merge_intents(work_item_id)"]
["index", "work_attachments_digest_idx", "work_attachments", "CREATE INDEX work_attachments_digest_idx\n             ON work_attachments(content_digest)"]
["index", "work_attachments_work_item_idx", "work_attachments", "CREATE INDEX work_attachments_work_item_idx\n             ON work_attachments(work_item_id, created_at)"]
["index", "work_attention_items_execution_idx", "work_attention_items", "CREATE INDEX work_attention_items_execution_idx\n                ON work_attention_items(execution_id, created_at)"]
["index", "work_attention_items_work_item_idx", "work_attention_items", "CREATE INDEX work_attention_items_work_item_idx\n            ON work_attention_items(work_item_id, created_at)"]
["index", "work_comments_by_artifact", "work_comments", "CREATE INDEX work_comments_by_artifact\n             ON work_comments(artifact_kind, artifact_id, status)"]
["index", "work_comments_by_revise_task", "work_comments", "CREATE INDEX work_comments_by_revise_task ON work_comments(revise_task_id)"]
["index", "work_comments_guide_version_idx", "work_comments", "CREATE INDEX work_comments_guide_version_idx ON work_comments(guide_version_id)"]
["index", "work_executions_ready_idx", "work_executions", "CREATE INDEX work_executions_ready_idx\n                ON work_executions(status, priority, created_at)"]
["index", "work_executions_work_item_idx", "work_executions", "CREATE INDEX work_executions_work_item_idx\n                ON work_executions(work_item_id, created_at)"]
["index", "work_item_dependencies_dependent_idx", "work_item_dependencies", "CREATE INDEX work_item_dependencies_dependent_idx\n                ON work_item_dependencies(dependent_id, relation)"]
["index", "work_item_dependencies_prereq_idx", "work_item_dependencies", "CREATE INDEX work_item_dependencies_prereq_idx\n                ON work_item_dependencies(prerequisite_id, relation)"]
["index", "work_runs_execution_idx", "work_runs", "CREATE INDEX work_runs_execution_idx\n                ON work_runs(execution_id, created_at)"]
["index", "work_runs_tmux_spawn_token_idx", "work_runs", "CREATE UNIQUE INDEX work_runs_tmux_spawn_token_idx\n                ON work_runs(tmux_spawn_token)\n                WHERE tmux_spawn_token IS NOT NULL"]
["index", "worker_proposals_work_item_idx", "worker_proposals", "CREATE INDEX worker_proposals_work_item_idx\n             ON worker_proposals(work_item_id, created_at)"]
["table", "answer_agent_runs", "answer_agent_runs", "CREATE TABLE answer_agent_runs (\n             id                 TEXT PRIMARY KEY,\n             comment_id         TEXT NOT NULL REFERENCES work_comments(id),\n             artifact_kind      TEXT NOT NULL,\n             artifact_id        TEXT NOT NULL,\n             doc_version        TEXT NOT NULL,\n             thread_turn        INTEGER NOT NULL DEFAULT 0,\n             status             TEXT NOT NULL,\n             workspace_lease_id TEXT,\n             reply_body         TEXT,\n             error_kind         TEXT,\n             created_at         TEXT NOT NULL,\n             completed_at       TEXT,\n             execution_id       TEXT REFERENCES work_executions(id) ON DELETE SET NULL\n         , workspace_positioned INTEGER)"]
["table", "attention_group_short_id_sequences", "attention_group_short_id_sequences", "CREATE TABLE attention_group_short_id_sequences (\n             product_id  TEXT PRIMARY KEY REFERENCES products(id),\n             next_value  INTEGER NOT NULL DEFAULT 1\n         )"]
["table", "attention_groups", "attention_groups", "CREATE TABLE attention_groups (\n             id                         TEXT PRIMARY KEY,\n             product_id                 TEXT NOT NULL REFERENCES products(id),\n             short_id                   INTEGER,\n             kind                       TEXT NOT NULL,\n             association_project_id     TEXT REFERENCES projects(id),\n             association_task_id        TEXT REFERENCES tasks(id),\n             source_kind                TEXT NOT NULL,\n             source_task_id             TEXT,\n             source_run_id              TEXT,\n             source_doc_path            TEXT,\n             source_doc_repo_remote_url TEXT,\n             source_doc_branch          TEXT,\n             grouping_key               TEXT NOT NULL,\n             generation                 INTEGER NOT NULL DEFAULT 0,\n             state                      TEXT NOT NULL DEFAULT 'open',\n             produced_artifact_kind     TEXT,\n             produced_artifact_ref      TEXT,\n             created_at                 TEXT NOT NULL,\n             actioned_at                TEXT,\n             dismissed_at               TEXT,\n             CHECK (\n                 (association_project_id IS NOT NULL AND association_task_id IS NULL)\n                 OR (association_project_id IS NULL  AND association_task_id IS NOT NULL)\n             )\n         )"]
["table", "attention_merges", "attention_merges", "CREATE TABLE attention_merges (\n             id                      TEXT PRIMARY KEY,\n             canonical_attention_id  TEXT REFERENCES attentions(id),\n             canonical_work_item_id  TEXT,\n             product_id              TEXT NOT NULL,\n             trigger                 TEXT NOT NULL,\n             duplicate_attention_id  TEXT,\n             candidate_summary       TEXT NOT NULL,\n             candidate_source        TEXT,\n             model                   TEXT NOT NULL,\n             decision_rationale      TEXT,\n             edits_applied           TEXT,\n             created_at              TEXT NOT NULL\n         )"]
["table", "attentions", "attentions", "CREATE TABLE attentions (\n             id                  TEXT PRIMARY KEY,\n             group_id            TEXT NOT NULL\n                                     REFERENCES attention_groups(id) ON DELETE CASCADE,\n             ordinal             INTEGER NOT NULL,\n             source_anchor       TEXT,\n             answer_state        TEXT NOT NULL DEFAULT 'open',\n             created_at          TEXT NOT NULL,\n             answered_at         TEXT,\n             question_type       TEXT,\n             prompt_text         TEXT,\n             choice_options      TEXT,\n             answer              TEXT,\n             proposed_name       TEXT,\n             proposed_description TEXT,\n             proposed_effort     TEXT,\n             proposed_work_kind  TEXT,\n             rationale           TEXT,\n             confidence_source   TEXT NOT NULL DEFAULT 'structured'\n         , score INTEGER NOT NULL DEFAULT 1, merged_into_attention_id TEXT, linked_work_item_id TEXT, source_proposal_id TEXT)"]
["table", "automation_dedup_suppressions", "automation_dedup_suppressions", "CREATE TABLE automation_dedup_suppressions (\n             id                 TEXT PRIMARY KEY,\n             automation_id      TEXT NOT NULL REFERENCES automations(id),\n             surviving_task_id  TEXT NOT NULL REFERENCES tasks(id),\n             attempted_name     TEXT NOT NULL,\n             matched_on         TEXT NOT NULL,\n             match_key          TEXT NOT NULL,\n             created_at         TEXT NOT NULL\n         )"]
["table", "automation_runs", "automation_runs", "CREATE TABLE automation_runs (\n             id                   TEXT PRIMARY KEY,\n             automation_id        TEXT NOT NULL REFERENCES automations(id),\n             scheduled_for        TEXT NOT NULL,\n             started_at           TEXT NOT NULL,\n             finished_at          TEXT,\n             triage_execution_id  TEXT,\n             outcome              TEXT NOT NULL,\n             produced_task_id     TEXT REFERENCES tasks(id),\n             detail               TEXT\n         , first_attempted_at TEXT)"]
["table", "automation_short_id_sequences", "automation_short_id_sequences", "CREATE TABLE automation_short_id_sequences (\n             product_id  TEXT PRIMARY KEY REFERENCES products(id),\n             next_value  INTEGER NOT NULL DEFAULT 1\n         )"]
["table", "automations", "automations", "CREATE TABLE automations (\n             id                    TEXT PRIMARY KEY,\n             short_id              INTEGER,\n             product_id            TEXT NOT NULL REFERENCES products(id),\n             name                  TEXT NOT NULL,\n             repo_remote_url       TEXT,\n             trigger_kind          TEXT NOT NULL,\n             trigger_config        TEXT NOT NULL,\n             standing_instruction  TEXT NOT NULL,\n             open_task_limit       INTEGER NOT NULL DEFAULT 1,\n             catch_up_window_secs  INTEGER,\n             enabled               INTEGER NOT NULL DEFAULT 1,\n             created_via           TEXT NOT NULL DEFAULT 'unknown',\n             created_at            TEXT NOT NULL,\n             updated_at            TEXT NOT NULL,\n             last_fired_at         TEXT,\n             last_outcome          TEXT,\n             next_due_at           TEXT\n         )"]
["table", "boothby_actions", "boothby_actions", "CREATE TABLE boothby_actions (\n             id            TEXT PRIMARY KEY,\n             -- NOT NULL per the design: an action is always part of a pass.\n             -- ON DELETE CASCADE so the retention prune of old passes takes\n             -- their journal detail with them (design \u00a7Retention).\n             pass_id       TEXT NOT NULL REFERENCES boothby_passes(id) ON DELETE CASCADE,\n             -- Ordinal within the pass; `(pass_id, seq)` is the read order.\n             seq           INTEGER NOT NULL,\n             -- Catalogue slug, e.g. 'close_stale_task'. Supplied by the\n             -- executor's verb catalogue (task 2), not inferred here: the\n             -- mutation layer sees a column delta, never the intent behind\n             -- it, and a guessed verb in an audit trail is worse than none.\n             verb          TEXT NOT NULL,\n             -- task | project | attention | attention_item | execution |\n             -- lease | workspace | file | issue. Unconstrained: the\n             -- operational verbs (task 9) target kinds that are not WorkDb\n             -- rows at all, and the catalogue is the authority on the set.\n             target_kind   TEXT NOT NULL,\n             target_id     TEXT NOT NULL,\n             -- JSON: the verb's inputs.\n             params        TEXT,\n             -- Agent-supplied one-liner, required by the design \u2014 an\n             -- unexplained autonomous mutation is exactly what the journal\n             -- exists to prevent.\n             rationale     TEXT NOT NULL,\n             -- JSON of the mutated fields before / after. Restricted to the\n             -- columns the mutation actually touched, so replaying\n             -- `pre_image` reverts exactly what Boothby changed and cannot\n             -- clobber a column another writer has moved since. `pre_image`\n             -- is NULL for I-class (irreversible) actions, which journal\n             -- `params` + evidence instead.\n             pre_image     TEXT,\n             -- Also the undo conflict check: undo compares the row's\n             -- current state against this before restoring `pre_image`.\n             post_image    TEXT,\n             reversibility TEXT NOT NULL\n                               CHECK (reversibility IN ('reversible', 'semi', 'irreversible')),\n             undo_state    TEXT NOT NULL DEFAULT 'none'\n                               CHECK (undo_state IN ('none', 'undoable', 'undone', 'expired', 'conflicted')),\n             undone_at     TEXT,\n             -- Undo is human-only; the Boothby session has no undo verb, so\n             -- it cannot launder its own mistakes.\n             undone_by     TEXT,\n             created_at    TEXT NOT NULL\n         )"]
["table", "boothby_cursors", "boothby_cursors", "CREATE TABLE boothby_cursors (\n             -- e.g. 'engine-trace', 'dispatch-events', 'transcript:<session>'.\n             source     TEXT PRIMARY KEY,\n             -- JSON: segment/offset or timestamp high-water mark.\n             position   TEXT NOT NULL,\n             updated_at TEXT NOT NULL\n         )"]
["table", "boothby_findings", "boothby_findings", "CREATE TABLE boothby_findings (\n             id                TEXT PRIMARY KEY,\n             -- Content-derived dedup key, and the memory that makes 'this\n             -- has happened 40 times' legible without a GROUP BY over\n             -- history. Also what a human veto suppresses.\n             fingerprint       TEXT NOT NULL UNIQUE,\n             kind              TEXT NOT NULL\n                                   CHECK (kind IN ('error', 'anomaly', 'perf', 'friction', 'taxonomy')),\n             -- JSON refs: log span / transcript span / row ids.\n             subject           TEXT NOT NULL,\n             first_seen        TEXT NOT NULL,\n             last_seen         TEXT NOT NULL,\n             occurrences       INTEGER NOT NULL DEFAULT 1 CHECK (occurrences >= 1),\n             status            TEXT NOT NULL\n                                   CHECK (status IN ('open', 'filed', 'resolved', 'suppressed')),\n             filed_kind        TEXT CHECK (filed_kind IS NULL OR filed_kind IN ('chore', 'github_issue')),\n             -- Task id or issue URL, per `filed_kind`.\n             filed_ref         TEXT,\n             suppressed_reason TEXT\n         )"]
["table", "boothby_passes", "boothby_passes", "CREATE TABLE boothby_passes (\n             id              TEXT PRIMARY KEY,\n             -- 'schedule' | 'event:<name>' | 'manual'. Left unconstrained\n             -- past the documented shapes: the event name is open-ended, so\n             -- a CHECK here would reject triggers the design allows.\n             trigger         TEXT NOT NULL,\n             started_at      TEXT NOT NULL,\n             -- NULL while the pass is in flight; set with `outcome`.\n             finished_at     TEXT,\n             outcome         TEXT\n                                 CHECK (outcome IS NULL OR outcome IN\n                                     ('completed', 'nothing_to_do', 'timed_out', 'failed', 'capped')),\n             actions_count   INTEGER NOT NULL DEFAULT 0,\n             proposals_count INTEGER NOT NULL DEFAULT 0,\n             findings_count  INTEGER NOT NULL DEFAULT 0,\n             -- Agent-authored, written by the `pass-summary` verb.\n             summary         TEXT,\n             session_id      TEXT,\n             transcript_path TEXT,\n             -- A pass is finished exactly when it has an outcome. Without\n             -- this a crashed pass could sit in flight forever holding an\n             -- outcome, or report `completed` with no end time.\n             CHECK ((outcome IS NULL) = (finished_at IS NULL))\n         )"]
["table", "ci_failure_suppressions", "ci_failure_suppressions", "CREATE TABLE ci_failure_suppressions (\n             work_item_id  TEXT NOT NULL,\n             head_sha      TEXT NOT NULL,\n             created_at    TEXT NOT NULL,\n             PRIMARY KEY (work_item_id, head_sha)\n         )"]
["table", "ci_inflight_observations", "ci_inflight_observations", "CREATE TABLE ci_inflight_observations (\n             work_item_id        TEXT NOT NULL,\n             head_sha            TEXT NOT NULL,\n             first_observed_at   TEXT NOT NULL,\n             alert_level_emitted TEXT NOT NULL DEFAULT 'none',\n             PRIMARY KEY (work_item_id, head_sha)\n         )"]
["table", "ci_remediations", "ci_remediations", "CREATE TABLE ci_remediations (\n             id                  TEXT PRIMARY KEY,\n             product_id          TEXT NOT NULL,\n             work_item_id        TEXT NOT NULL,\n             pr_url              TEXT NOT NULL,\n             pr_number           INTEGER NOT NULL,\n             head_branch         TEXT NOT NULL,\n             head_sha_at_trigger TEXT NOT NULL,\n             head_sha_after      TEXT,\n             attempt_kind        TEXT NOT NULL,\n             consumes_budget     INTEGER NOT NULL,\n             failed_checks       TEXT NOT NULL,\n             triage_class        TEXT,\n             log_excerpt         TEXT,\n             status              TEXT NOT NULL,\n             failure_reason      TEXT,\n             cube_lease_id       TEXT,\n             cube_workspace_id   TEXT,\n             worker_id           TEXT,\n             created_at          TEXT NOT NULL,\n             started_at          TEXT,\n             finished_at         TEXT, failure_kind TEXT NOT NULL DEFAULT 'pr_branch_ci', before_commit_sha TEXT, revision_task_id TEXT,\n             UNIQUE (work_item_id, head_sha_at_trigger, attempt_kind)\n         )"]
["table", "comment_thread_entries", "comment_thread_entries", "CREATE TABLE comment_thread_entries (\n             id                   TEXT PRIMARY KEY,\n             comment_id           TEXT NOT NULL REFERENCES work_comments(id),\n             entry_kind           TEXT NOT NULL,\n             author               TEXT NOT NULL,\n             body                 TEXT NOT NULL,\n             revise_task_id       TEXT,\n             answer_agent_run_id  TEXT REFERENCES answer_agent_runs(id),\n             created_at           TEXT NOT NULL\n         )"]
["table", "conflict_resolutions", "conflict_resolutions", "CREATE TABLE \"conflict_resolutions\" (\n             id                  TEXT PRIMARY KEY,\n             product_id          TEXT NOT NULL,\n             work_item_id        TEXT NOT NULL,\n             pr_url              TEXT NOT NULL,\n             pr_number           INTEGER NOT NULL,\n             head_branch         TEXT NOT NULL,\n             base_branch         TEXT NOT NULL,\n             base_sha_at_trigger TEXT,\n             head_sha_before     TEXT,\n             head_sha_after      TEXT,\n             status              TEXT NOT NULL,\n             failure_reason      TEXT,\n             cube_lease_id       TEXT,\n             cube_workspace_id   TEXT,\n             worker_id           TEXT,\n             conflict_diagnosis  TEXT,\n             created_at          TEXT NOT NULL,\n             started_at          TEXT,\n             finished_at         TEXT,\n             revision_task_id    TEXT, event_source TEXT NOT NULL DEFAULT 'review_watch', conflict_class TEXT, resolved_by_rung INTEGER, mechanical_rung_in_flight INTEGER,\n             UNIQUE (work_item_id, base_sha_at_trigger, head_sha_before)\n         )"]
["table", "decision_short_id_sequences", "decision_short_id_sequences", "CREATE TABLE decision_short_id_sequences (\n             product_id TEXT PRIMARY KEY,\n             next_value INTEGER NOT NULL\n         )"]
["table", "editorial_actions", "editorial_actions", "CREATE TABLE editorial_actions (\n             id           INTEGER PRIMARY KEY,\n             product_id   TEXT NOT NULL REFERENCES products(id),\n             execution_id TEXT,\n             pr_url       TEXT,\n             tool_command TEXT NOT NULL,\n             action       TEXT NOT NULL CHECK (action IN ('allow', 'rewrite', 'deny')),\n             reason       TEXT,\n             created_at   TEXT NOT NULL\n         )"]
["table", "effort_escalations", "effort_escalations", "CREATE TABLE effort_escalations (\n             id             TEXT PRIMARY KEY,\n             product_id     TEXT NOT NULL,\n             work_item_id   TEXT NOT NULL,\n             original_level TEXT NOT NULL,\n             new_level      TEXT NOT NULL,\n             markers        TEXT NOT NULL,\n             rule_id        TEXT,\n             created_at     TEXT NOT NULL\n         )"]
["table", "execution_bookmarks", "execution_bookmarks", "CREATE TABLE execution_bookmarks (\n        execution_id TEXT PRIMARY KEY REFERENCES work_executions(id),\n        repo_path TEXT NOT NULL,\n        host_id TEXT NOT NULL,\n        recovered_from TEXT,\n        recovered_work INTEGER\n    )"]
["table", "execution_driver_decisions", "execution_driver_decisions", "CREATE TABLE execution_driver_decisions (\n             execution_id      TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,\n             work_item_id      TEXT NOT NULL,\n             driver            TEXT,\n             reason            TEXT NOT NULL,\n             split_at_decision TEXT,\n             created_at        TEXT NOT NULL\n         )"]
["table", "github_api_calls", "github_api_calls", "CREATE TABLE github_api_calls (\n             id               INTEGER PRIMARY KEY,\n             -- Epoch MILLISECONDS (integer), not a string. See the doc\n             -- comment on migrate_github_api_calls_table.\n             started_at_ms    INTEGER NOT NULL,\n             -- Subsystem that made the call ('merge_poller.sweep',\n             -- 'ci_watch', \u2026), or 'unattributed' when no scope was active.\n             caller           TEXT NOT NULL,\n             -- 'graphql' | 'rest' | 'cli'. GraphQL and REST are metered\n             -- against separate hourly buckets and must not be summed.\n             api              TEXT NOT NULL,\n             verb             TEXT NOT NULL,\n             endpoint         TEXT NOT NULL,\n             -- 'ok' | 'error' | 'rate_limited'.\n             outcome          TEXT NOT NULL,\n             duration_ms      INTEGER NOT NULL,\n             -- GraphQL points this call cost (REST: 1 request). NULL when\n             -- the response carried no reading.\n             points_cost      INTEGER,\n             points_remaining INTEGER,\n             points_limit     INTEGER,\n             -- Epoch MILLISECONDS (integer) of the quota-window reset.\n             reset_at_ms      INTEGER\n         )"]
["table", "github_merge_intents", "github_merge_intents", "CREATE TABLE github_merge_intents (\n             id           TEXT PRIMARY KEY,\n             work_item_id TEXT NOT NULL,\n             pr_url       TEXT NOT NULL,\n             head_sha     TEXT NOT NULL,\n             status       TEXT NOT NULL,\n             created_at   TEXT NOT NULL\n         )"]
["table", "guide_comment_outcomes", "guide_comment_outcomes", "CREATE TABLE guide_comment_outcomes (\n             comment_id TEXT PRIMARY KEY,\n             revise_task_id TEXT NOT NULL,\n             disposition TEXT NOT NULL,\n             response TEXT NOT NULL,\n             request_regeneration INTEGER NOT NULL DEFAULT 0,\n             created_at TEXT NOT NULL\n         )"]
["table", "host_capabilities", "host_capabilities", "CREATE TABLE host_capabilities (\n             host_id    TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,\n             capability TEXT NOT NULL,\n             source     TEXT NOT NULL,\n             PRIMARY KEY (host_id, capability)\n         )"]
["table", "hosts", "hosts", "CREATE TABLE hosts (\n             id             TEXT PRIMARY KEY,\n             ssh_target     TEXT,\n             pool_size      INTEGER NOT NULL DEFAULT 1,\n             enabled        INTEGER NOT NULL DEFAULT 1,\n             last_seen_at   TEXT,\n             last_error_text TEXT,\n             created_at     TEXT NOT NULL\n         , consecutive_failures INTEGER NOT NULL DEFAULT 0)"]
["table", "idea_short_id_sequences", "idea_short_id_sequences", "CREATE TABLE idea_short_id_sequences (\n             product_id TEXT PRIMARY KEY,\n             next_value INTEGER NOT NULL\n         )"]
["table", "ideas", "ideas", "CREATE TABLE ideas (\n             id                TEXT PRIMARY KEY,\n             short_id          INTEGER,\n             product_id        TEXT NOT NULL,\n             name              TEXT NOT NULL,\n             body              TEXT NOT NULL DEFAULT '',\n             status            TEXT NOT NULL DEFAULT 'draft',\n             graduated_to_id   TEXT,\n             created_via       TEXT NOT NULL DEFAULT 'unknown',\n             created_at        TEXT NOT NULL,\n             updated_at        TEXT NOT NULL\n         )"]
["table", "magic_wand_dispatches", "magic_wand_dispatches", "CREATE TABLE magic_wand_dispatches (\n             id            TEXT PRIMARY KEY,\n             comment_id    TEXT NOT NULL REFERENCES work_comments(id),\n             artifact_kind TEXT NOT NULL,\n             artifact_id   TEXT NOT NULL,\n             doc_version   TEXT NOT NULL,\n             status        TEXT NOT NULL,\n             input_tokens  INTEGER,\n             output_tokens INTEGER,\n             result_md     TEXT,\n             error_kind    TEXT,\n             anchor_warning INTEGER NOT NULL DEFAULT 0,\n             created_at    TEXT NOT NULL,\n             resolved_at   TEXT\n         , chore_id TEXT)"]
["table", "metadata", "metadata", "CREATE TABLE metadata (\n                key TEXT PRIMARY KEY,\n                value TEXT NOT NULL\n            )"]
["table", "metrics_counter", "metrics_counter", "CREATE TABLE metrics_counter (\n             name           TEXT PRIMARY KEY,\n             value          INTEGER NOT NULL,\n             updated_at_ms  INTEGER NOT NULL,\n             description    TEXT NOT NULL\n         )"]
["table", "metrics_gauge", "metrics_gauge", "CREATE TABLE metrics_gauge (\n             name             TEXT PRIMARY KEY,\n             value            INTEGER NOT NULL,\n             observed_at_ms   INTEGER NOT NULL,\n             description      TEXT NOT NULL\n         )"]
["table", "pane_summaries", "pane_summaries", "CREATE TABLE pane_summaries (\n                work_item_id TEXT PRIMARY KEY,\n                summary TEXT NOT NULL,\n                basis_hash TEXT NOT NULL,\n                created_at TEXT NOT NULL\n            )"]
["table", "planner_runs", "planner_runs", "CREATE TABLE planner_runs (\n             id             TEXT PRIMARY KEY,\n             project_id     TEXT NOT NULL,\n             product_id     TEXT NOT NULL,\n             design_task_id TEXT,\n             caller         TEXT NOT NULL,\n             doc_ref        TEXT,\n             model          TEXT,\n             input_summary  TEXT,\n             raw_output     TEXT,\n             effort_audit   TEXT,\n             notes          TEXT,\n             outcome        TEXT NOT NULL,\n             result_summary TEXT,\n             created_at     TEXT NOT NULL,\n             updated_at     TEXT NOT NULL\n         )"]
["table", "pr_review_batch_members", "pr_review_batch_members", "CREATE TABLE pr_review_batch_members (\n             id                 TEXT PRIMARY KEY,\n             batch_id           TEXT NOT NULL REFERENCES pr_review_batches(id) ON DELETE CASCADE,\n             attempt            INTEGER NOT NULL CHECK (attempt >= 1),\n             created_at         TEXT NOT NULL,\n             provider_effort    TEXT NOT NULL,\n             requested_driver   TEXT NOT NULL,\n             resolved_model     TEXT NOT NULL,\n             role               TEXT NOT NULL CHECK (role IN ('claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')),\n             status             TEXT NOT NULL CHECK (status IN ('pending', 'running', 'reported', 'failed')),\n             updated_at         TEXT NOT NULL,\n             execution_id       TEXT REFERENCES work_executions(id) ON DELETE SET NULL,\n             report_proposal_id TEXT,\n             terminal_at        TEXT,\n             UNIQUE (batch_id, role, attempt),\n             UNIQUE (execution_id)\n         )"]
["table", "pr_review_batches", "pr_review_batches", "CREATE TABLE \"pr_review_batches\" (\n                 id TEXT PRIMARY KEY,\n                 cycle_root_id TEXT NOT NULL,\n                 base_sha TEXT NOT NULL,\n                 classification_json TEXT NOT NULL,\n                 created_at TEXT NOT NULL,\n                 phase TEXT NOT NULL CHECK (phase IN ('pre_merge', 'post_merge')),\n                 pr_number INTEGER NOT NULL,\n                 pr_url TEXT NOT NULL,\n                 status TEXT NOT NULL CHECK (status IN ('collecting', 'supervising', 'applying', 'completed', 'failed')),\n                 target_sha TEXT NOT NULL,\n                 updated_at TEXT NOT NULL,\n                 completed_at TEXT,\n                 final_verdict_proposal_id TEXT,\n                 merge_sha TEXT,\n                 generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1), explicit INTEGER NOT NULL DEFAULT 0, producing_work_item_id TEXT,\n                 CHECK (phase = 'pre_merge' OR generation = 1),\n                 UNIQUE (cycle_root_id, phase, target_sha, generation)\n             )"]
["table", "pr_review_guide_attempts", "pr_review_guide_attempts", "CREATE TABLE pr_review_guide_attempts (\n            id TEXT PRIMARY KEY,\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),\n            comparison_id TEXT NOT NULL REFERENCES pr_review_guide_source_comparisons(id),\n            request_epoch INTEGER NOT NULL,\n            ordinal INTEGER NOT NULL,\n            execution_id TEXT,\n            status TEXT NOT NULL,\n            prompt_version TEXT NOT NULL,\n            driver TEXT,\n            model TEXT,\n            effort_value TEXT,\n            error TEXT,\n            retries INTEGER NOT NULL DEFAULT 0,\n            idempotency_token TEXT,\n            created_at TEXT NOT NULL,\n            started_at TEXT,\n            finished_at TEXT\n        , provider_usage_json TEXT, failed_pre_start INTEGER NOT NULL DEFAULT 0, failed_by_build TEXT)"]
["table", "pr_review_guide_request_tokens", "pr_review_guide_request_tokens", "CREATE TABLE pr_review_guide_request_tokens (\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id) ON DELETE CASCADE,\n            token TEXT NOT NULL,\n            attempt_id TEXT NOT NULL REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE,\n            PRIMARY KEY (series_id, token)\n        )"]
["table", "pr_review_guide_source_comparisons", "pr_review_guide_source_comparisons", "CREATE TABLE pr_review_guide_source_comparisons (\n            id TEXT PRIMARY KEY,\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),\n            observation_sequence INTEGER NOT NULL,\n            observed_base_sha TEXT NOT NULL,\n            merge_base_sha TEXT NOT NULL,\n            head_sha TEXT NOT NULL,\n            trigger TEXT NOT NULL,\n            packet_hash TEXT NOT NULL,\n            complete INTEGER NOT NULL CHECK (complete IN (0, 1)),\n            omission_count INTEGER NOT NULL DEFAULT 0,\n            packet_path TEXT,\n            omission_summary_json TEXT,\n            captured_at TEXT NOT NULL, probe_base_sha TEXT, attempt_count INTEGER NOT NULL DEFAULT 1,\n            UNIQUE(series_id, observed_base_sha, head_sha)\n        )"]
["table", "pr_review_guide_source_observation_sequence", "pr_review_guide_source_observation_sequence", "CREATE TABLE pr_review_guide_source_observation_sequence (\n            id INTEGER PRIMARY KEY CHECK (id = 1),\n            last_sequence INTEGER NOT NULL\n        )"]
["table", "pr_review_guide_source_series", "pr_review_guide_source_series", "CREATE TABLE pr_review_guide_source_series (\n            id TEXT PRIMARY KEY,\n            root_task_id TEXT NOT NULL,\n            canonical_pr_url TEXT NOT NULL UNIQUE,\n            latest_observation_sequence INTEGER NOT NULL DEFAULT 0,\n            selected_comparison_id TEXT,\n            last_capture_error TEXT,\n            created_at TEXT NOT NULL,\n            updated_at TEXT NOT NULL\n        , guide_lifecycle TEXT NOT NULL DEFAULT 'idle', request_epoch INTEGER NOT NULL DEFAULT 0, readable_version_id TEXT)"]
["table", "pr_review_guide_versions", "pr_review_guide_versions", "CREATE TABLE pr_review_guide_versions (\n            id TEXT PRIMARY KEY,\n            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),\n            comparison_id TEXT NOT NULL REFERENCES pr_review_guide_source_comparisons(id),\n            attempt_id TEXT NOT NULL REFERENCES pr_review_guide_attempts(id),\n            markdown TEXT NOT NULL,\n            raw_output TEXT NOT NULL,\n            content_hash TEXT NOT NULL,\n            prompt_version TEXT NOT NULL,\n            generated_at TEXT NOT NULL\n        )"]
["table", "pr_review_verdicts", "pr_review_verdicts", "CREATE TABLE pr_review_verdicts (\n             id                  TEXT PRIMARY KEY,\n             execution_id        TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n             work_item_id        TEXT NOT NULL,\n             head_sha            TEXT,\n             findings_count      INTEGER NOT NULL DEFAULT 0,\n             revision_warranted  INTEGER NOT NULL DEFAULT 0,\n             gate_outcome        TEXT NOT NULL,\n             revision_task_id    TEXT,\n             created_at          TEXT NOT NULL\n         , batch_id TEXT, proposal_id TEXT)"]
["table", "product_decisions", "product_decisions", "CREATE TABLE product_decisions (\n             id                    TEXT PRIMARY KEY,\n             short_id              INTEGER,\n             product_id            TEXT NOT NULL,\n             kind                  TEXT NOT NULL,\n             status                TEXT NOT NULL DEFAULT 'active',\n             title                 TEXT NOT NULL,\n             body                  TEXT NOT NULL,\n             keywords              TEXT,\n             related_work_item_id  TEXT,\n             superseded_by         TEXT,\n             created_by            TEXT NOT NULL,\n             created_via           TEXT NOT NULL DEFAULT 'unknown',\n             created_at            TEXT NOT NULL,\n             updated_at            TEXT NOT NULL\n         )"]
["table", "products", "products", "CREATE TABLE products (\n                id TEXT PRIMARY KEY,\n                name TEXT NOT NULL,\n                slug TEXT NOT NULL UNIQUE,\n                description TEXT NOT NULL DEFAULT '',\n                repo_remote_url TEXT,\n                status TEXT NOT NULL,\n                created_at TEXT NOT NULL,\n                updated_at TEXT NOT NULL,\n                last_status_actor TEXT,\n                status_basis TEXT,\n                default_model TEXT,\n                default_driver TEXT,\n                ci_attempt_budget INTEGER NOT NULL DEFAULT 3,\n                dispatch_preamble TEXT,\n                design_guidance TEXT,\n                external_tracker_kind TEXT,\n                external_tracker_config TEXT,\n                design_repo TEXT,\n                worker_branch_prefix TEXT,\n                merge_mechanism TEXT\n            , auto_pr_maintenance_enabled INTEGER NOT NULL DEFAULT 1, docs_repo TEXT, editorial_rules TEXT)"]
["table", "project_property_audit", "project_property_audit", "CREATE TABLE project_property_audit (\n                id          TEXT PRIMARY KEY,\n                project_id  TEXT NOT NULL,\n                property    TEXT NOT NULL,\n                old_value   TEXT,\n                new_value   TEXT,\n                actor       TEXT NOT NULL,\n                changed_at  TEXT NOT NULL\n            , basis TEXT)"]
["table", "projects", "projects", "CREATE TABLE \"projects\" (\n    id TEXT PRIMARY KEY,\n    product_id TEXT NOT NULL REFERENCES products(id),\n    name TEXT NOT NULL,\n    slug TEXT NOT NULL,\n    description TEXT NOT NULL DEFAULT '',\n    goal TEXT NOT NULL DEFAULT '',\n    status TEXT NOT NULL CHECK (status IN ('planned', 'active', 'blocked', 'done', 'archived')),\n    priority TEXT NOT NULL,\n    created_at TEXT NOT NULL,\n    updated_at TEXT NOT NULL,\n    design_doc_repo_remote_url TEXT,\n    design_doc_branch TEXT,\n    design_doc_path TEXT,\n    last_status_actor TEXT NOT NULL DEFAULT 'human',\n    short_id INTEGER\n, status_basis TEXT)"]
["table", "short_id_sequences", "short_id_sequences", "CREATE TABLE short_id_sequences (\n             product_id  TEXT PRIMARY KEY REFERENCES products(id),\n             next_value  INTEGER NOT NULL DEFAULT 1\n         )"]
["table", "task_blocked_signals", "task_blocked_signals", "CREATE TABLE task_blocked_signals (\n             work_item_id  TEXT NOT NULL,\n             reason        TEXT NOT NULL,\n             attempt_id    TEXT,\n             created_at    TEXT NOT NULL,\n             cleared_at    TEXT,\n             PRIMARY KEY (work_item_id, reason)\n         )"]
["table", "task_targets", "task_targets", "CREATE TABLE task_targets (\n             id         TEXT PRIMARY KEY,\n             task_id    TEXT NOT NULL REFERENCES tasks(id),\n             kind       TEXT NOT NULL CHECK (kind IN ('file', 'symbol')),\n             value      TEXT NOT NULL,\n             created_at TEXT NOT NULL\n         )"]
["table", "tasks", "tasks", "CREATE TABLE \"tasks\" (\n    id TEXT PRIMARY KEY,\n    product_id TEXT NOT NULL REFERENCES products(id),\n    project_id TEXT REFERENCES projects(id),\n    kind TEXT NOT NULL,\n    name TEXT NOT NULL,\n    description TEXT NOT NULL DEFAULT '',\n    status TEXT NOT NULL CHECK (status IN ('todo', 'active', 'blocked', 'in_review', 'done', 'archived')),\n    ordinal INTEGER,\n    pr_url TEXT,\n    deleted_at TEXT,\n    created_at TEXT NOT NULL,\n    updated_at TEXT NOT NULL,\n    autostart INTEGER NOT NULL DEFAULT 1,\n    deferred INTEGER NOT NULL DEFAULT 0,\n    human_driven INTEGER NOT NULL DEFAULT 0,\n    design_reasoning_effort_xhigh INTEGER NOT NULL DEFAULT 0,\n    completion_summary TEXT,\n    priority TEXT NOT NULL DEFAULT 'medium',\n    repo_remote_url TEXT,\n    created_via TEXT NOT NULL DEFAULT 'unknown',\n    effort_level TEXT,\n    model_override TEXT,\n    reasoning TEXT,\n    driver TEXT,\n    ci_attempt_budget INTEGER,\n    ci_attempts_used INTEGER NOT NULL DEFAULT 0,\n    external_ref_kind TEXT,\n    external_ref_canonical_id TEXT,\n    external_ref_raw TEXT,\n    external_ref_synced_at TEXT,\n    external_ref_unbound_at TEXT,\n    last_status_actor TEXT NOT NULL DEFAULT 'human',\n    blocked_reason TEXT,\n    blocked_attempt_id TEXT,\n    doc_repo_remote_url TEXT,\n    doc_branch TEXT,\n    doc_path TEXT,\n    short_id INTEGER,\n    ci_required_state TEXT,\n    review_required_state TEXT,\n    ci_required_detail TEXT,\n    review_required_detail TEXT,\n    pr_state_polled_at TEXT,\n    merge_queue_state TEXT,\n    pr_mergeable_state TEXT,\n    parent_task_id TEXT,\n    source_automation_id TEXT REFERENCES automations(id),\n    external_ref_upstream_title TEXT,\n    external_ref_upstream_body TEXT,\n    external_ref_upstream_checksum TEXT,\n    external_ref_boss_checksum TEXT,\n    review_cycle INTEGER NOT NULL DEFAULT 0,\n    last_reviewed_sha TEXT,\n    origin_task_short_id INTEGER,\n    origin_pr_number INTEGER,\n    completed_at TEXT,\n    planner_run_id TEXT,\n    archived_by TEXT,\n    archived_at TEXT,\n    archived_reason TEXT,\n    dispatch_failed_reason TEXT,\n    dispatch_failed_error TEXT,\n    dispatch_failed_at TEXT,\n    merge_queue_detail TEXT,\n    blocked_detail TEXT,\n    effort_matched_rule TEXT,\n    effort_reasons TEXT,\n    pr_merge_state_status TEXT,\n    pr_head_sha TEXT,\n    pr_status_observed_at TEXT,\n    tags TEXT NOT NULL DEFAULT '[]'\n)"]
["table", "trunk_merge_intents", "trunk_merge_intents", "CREATE TABLE trunk_merge_intents (\n             id                   TEXT PRIMARY KEY,\n             work_item_id         TEXT NOT NULL,\n             pr_url               TEXT NOT NULL,\n             pr_number            INTEGER NOT NULL,\n             repo                 TEXT NOT NULL,\n             target_branch        TEXT NOT NULL,\n             status               TEXT NOT NULL,\n             last_trunk_state     TEXT,\n             last_trunk_state_at  TEXT,\n             submit_count         INTEGER NOT NULL DEFAULT 1,\n             created_at           TEXT NOT NULL\n         , adopted_at_head_sha TEXT, adopted_at_check_completed_at TEXT)"]
["table", "work_attachments", "work_attachments", "CREATE TABLE work_attachments (\n             id             TEXT PRIMARY KEY,\n             execution_id   TEXT NOT NULL,\n             work_item_id   TEXT NOT NULL,\n             caption        TEXT NOT NULL DEFAULT '',\n             content_digest TEXT NOT NULL,\n             media_type     TEXT NOT NULL,\n             pixel_width    INTEGER NOT NULL,\n             pixel_height   INTEGER NOT NULL,\n             size_bytes     INTEGER NOT NULL,\n             source_name    TEXT NOT NULL,\n             created_at     TEXT NOT NULL,\n             reclaimed_at   TEXT,\n             UNIQUE (execution_id, content_digest)\n         )"]
["table", "work_attention_items", "work_attention_items", "CREATE TABLE work_attention_items (\n                id TEXT PRIMARY KEY,\n                execution_id TEXT REFERENCES work_executions(id) ON DELETE CASCADE,\n                work_item_id TEXT,\n                kind TEXT NOT NULL,\n                status TEXT NOT NULL,\n                title TEXT NOT NULL,\n                body_markdown TEXT NOT NULL,\n                created_at TEXT NOT NULL,\n                resolved_at TEXT,\n                converted_task_id TEXT,\n                last_raised_at TEXT,\n                CHECK (\n                    (execution_id IS NOT NULL AND work_item_id IS NULL)\n                    OR (execution_id IS NULL AND work_item_id IS NOT NULL)\n                )\n            )"]
["table", "work_capability_requirements", "work_capability_requirements", "CREATE TABLE work_capability_requirements (\n             subject_kind TEXT NOT NULL,\n             subject_id   TEXT NOT NULL,\n             capability   TEXT NOT NULL,\n             PRIMARY KEY (subject_kind, subject_id, capability)\n         )"]
["table", "work_comments", "work_comments", "CREATE TABLE work_comments (\n             id                            TEXT PRIMARY KEY,\n             artifact_kind                 TEXT NOT NULL,\n             artifact_id                   TEXT NOT NULL,\n             doc_version                   TEXT NOT NULL,\n             anchor_json                   TEXT NOT NULL,\n             body                          TEXT NOT NULL,\n             author                        TEXT NOT NULL,\n             status                        TEXT NOT NULL,\n             status_actor                  TEXT,\n             last_resolved_with            TEXT,\n             plain_text_projection_version INTEGER NOT NULL DEFAULT 0,\n             created_at                    TEXT NOT NULL,\n             updated_at                    TEXT NOT NULL,\n             dismissed_at                  TEXT\n         , intent TEXT, intent_confidence REAL, intent_classified_at TEXT, intent_overridden_by TEXT, revise_task_id TEXT, intent_classification_failed_at TEXT, intent_classification_error TEXT, reopened_at TEXT, guide_version_id TEXT REFERENCES pr_review_guide_versions(id), guide_context_json TEXT)"]
["table", "work_executions", "work_executions", "CREATE TABLE work_executions (\n                id TEXT PRIMARY KEY,\n                work_item_id TEXT NOT NULL,\n                kind TEXT NOT NULL,\n                status TEXT NOT NULL,\n                repo_remote_url TEXT NOT NULL,\n                cube_repo_id TEXT,\n                cube_lease_id TEXT,\n                cube_workspace_id TEXT,\n                workspace_path TEXT,\n                priority INTEGER NOT NULL DEFAULT 0,\n                preferred_workspace_id TEXT,\n                created_at TEXT NOT NULL,\n                started_at TEXT,\n                finished_at TEXT\n            , worker_branch_prefix TEXT, pre_start_failure_count INTEGER NOT NULL DEFAULT 0, dispatch_not_before TEXT, pr_url TEXT, pr_head_before TEXT, pr_head_after TEXT, pr_body_before TEXT, metadata_fix_confirmed_at TEXT, pinned_host_id TEXT, host_id TEXT, prefer_is_soft INTEGER NOT NULL DEFAULT 0, transient_failure_count INTEGER NOT NULL DEFAULT 0, allow_dirty INTEGER NOT NULL DEFAULT 0, branch_naming TEXT, dispatch_wait_reason TEXT, dispatch_wait_since TEXT, stop_seen INTEGER NOT NULL DEFAULT 0, revision_stop_contributed_head TEXT, pr_title_before TEXT, driver_runtime_state TEXT, driver TEXT, model TEXT, effort_level TEXT, pr_head_baseline_absorbed INTEGER NOT NULL DEFAULT 0, run_done_declared_at TEXT, run_done_outcome TEXT, run_undeclared_at TEXT, last_error TEXT)"]
["table", "work_item_dependencies", "work_item_dependencies", "CREATE TABLE work_item_dependencies (\n                dependent_id     TEXT NOT NULL,\n                prerequisite_id  TEXT NOT NULL,\n                relation         TEXT NOT NULL DEFAULT 'blocks',\n                created_at       TEXT NOT NULL,\n                PRIMARY KEY (dependent_id, prerequisite_id, relation),\n                CHECK (dependent_id <> prerequisite_id)\n            )"]
["table", "work_runs", "work_runs", "CREATE TABLE work_runs (\n                id TEXT PRIMARY KEY,\n                execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n                agent_id TEXT NOT NULL,\n                status TEXT NOT NULL,\n                error_text TEXT,\n                result_summary TEXT,\n                transcript_path TEXT,\n                artifacts_path TEXT,\n                created_at TEXT NOT NULL,\n                started_at TEXT,\n                liveness_anchor_at TEXT,\n                finished_at TEXT,\n                host_id TEXT NOT NULL DEFAULT 'local',\n                cube_workspace_id TEXT,\n                remote_pid INTEGER,\n                shell_pid INTEGER,\n                tmux_server_label TEXT,\n                tmux_session_name TEXT,\n                tmux_spawn_token TEXT,\n                tmux_spawn_state TEXT,\n                tmux_pane_pid INTEGER,\n                tmux_hosted INTEGER NOT NULL DEFAULT 0,\n                tmux_observed_pane_dead INTEGER,\n                tmux_observed_pane_dead_status TEXT,\n                tmux_observed_session_name TEXT,\n                tmux_pane_observation TEXT\n            , progress_session_id TEXT, model TEXT, output_tokens INTEGER, input_tokens INTEGER, cache_creation_tokens INTEGER, cache_read_tokens INTEGER, cache_creation_5m_tokens INTEGER, cache_creation_1h_tokens INTEGER, rounds INTEGER, agent_active_ms INTEGER, turn_boundary_at TEXT, progress_ingress_checkpoint TEXT, semantic_progress_at TEXT, semantic_tool_condition TEXT, tmux_pane_observation_at TEXT)"]
["table", "worker_proposals", "worker_proposals", "CREATE TABLE worker_proposals (\n             id              TEXT PRIMARY KEY,\n             execution_id    TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,\n             work_item_id    TEXT,\n             kind            TEXT NOT NULL,\n             payload_json    TEXT NOT NULL,\n             idempotency_key TEXT NOT NULL,\n             state           TEXT NOT NULL DEFAULT 'proposed',\n             decided_by      TEXT,\n             decision_reason TEXT,\n             applied_ref     TEXT,\n             created_at      TEXT NOT NULL,\n             decided_at      TEXT,\n             UNIQUE (execution_id, idempotency_key)\n         )"]
["trigger", "immutable_guide_comment_context", "work_comments", "CREATE TRIGGER immutable_guide_comment_context\n         BEFORE UPDATE OF artifact_kind, artifact_id, guide_version_id, guide_context_json,\n                          anchor_json, doc_version, plain_text_projection_version ON work_comments\n         WHEN OLD.guide_version_id IS NOT NULL\n         BEGIN SELECT RAISE(ABORT, 'guide comment authored context is immutable'); END"]
"###;
}
