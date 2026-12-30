//! Indexes for the reads the engine repeats on a timer.
//!
//! The scheduler beat, the merge poller and the once-a-minute sweeps each
//! look for a handful of live rows: tasks in one open status, executions
//! that have not finished, undecided proposals, runs on a remote host.
//! Without an index on the column that says "live", each of those reads
//! walks its whole table on every tick, and for `tasks` and
//! `worker_proposals` follows every row's overflow chain as well, because
//! the columns being tested are stored after the description or payload.
//! Summed over the timers, an idle engine would re-read its database several
//! times a minute.
//!
//! Five of the seven are partial: they hold only the live rows, so they stay
//! a few pages however much history accumulates. A partial index can only
//! serve a statement whose `WHERE` repeats its predicate, literal for
//! literal, so keep the two in step. Where the planner still prefers a wider
//! index (it estimates an empty partial index at the size of its table), the
//! statement names the index with `INDEXED BY`.
//!
//! See `tools/boss/docs/work-db-read-volume.md` for the measurements and the
//! read-budget test that guards these reads.
use super::{Connection, Result};

/// Live cards of one product by status, so the execution reconcile reads
/// neither finished cards nor other products' cards under the write lock.
/// The `autostart` predicate repeats a term of that query on purpose: a partial
/// index serves only queries carrying its terms, which keeps the planner from
/// moving other `tasks` reads onto this one.
pub(super) const PRODUCT_STATUS_INDEX_MIGRATION_ID: &str = "20261223_2359_tasks_product_status_idx";

pub(super) fn migrate_product_status_index(conn: &Connection) -> Result<()> {
    apply_with_stat1_guard(
        conn,
        "CREATE INDEX IF NOT EXISTS tasks_product_status_idx
             ON tasks(product_id, status)
             WHERE deleted_at IS NULL AND (status <> 'todo' OR autostart <> 0);",
        "ANALYZE tasks_product_status_idx;",
    )
}

fn execution_statuses_sql(terminal: bool) -> String {
    boss_protocol::ExecutionStatus::ALL
        .iter()
        .filter(|status| status.is_terminal() == terminal)
        .map(|status| format!("'{}'", status.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every execution status that is not terminal, as the body of an SQL `IN`
/// list. Unfinished executions are found through the existing status index
/// `work_executions_ready_idx`, which can seek a list of statuses but not
/// `status NOT IN (<terminal>)`. A partial index on that predicate would
/// compete with `work_executions_in_flight_idx`, which has the same one, for
/// the statement that index was built for. Built from the enum so a status
/// added later is included.
pub(crate) fn unfinished_execution_statuses_sql() -> String {
    execution_statuses_sql(false)
}

/// Every terminal execution status, as the body of an SQL `IN` list.
pub(crate) fn terminal_execution_statuses_sql() -> String {
    execution_statuses_sql(true)
}

/// The indexes above. The schema baseline creates them; these statements are
/// kept for the read-budget test, which rebuilds them on an analyzed database.
#[cfg(test)]
pub(super) const INDEXES_SQL: &str = "
    CREATE INDEX IF NOT EXISTS tasks_status_idx
        ON tasks(status, deleted_at);
    CREATE INDEX IF NOT EXISTS tasks_open_idx
        ON tasks(status, deleted_at)
        WHERE status NOT IN ('done', 'archived');
    CREATE INDEX IF NOT EXISTS tasks_dispatch_failed_idx
        ON tasks(id)
        WHERE dispatch_failed_reason IS NOT NULL;
    CREATE INDEX IF NOT EXISTS work_executions_finished_at_idx
        ON work_executions(CAST(finished_at AS INTEGER));
    CREATE INDEX IF NOT EXISTS work_executions_terminal_lease_idx
        ON work_executions(created_at, id)
        WHERE cube_lease_id IS NOT NULL
          AND status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned');
    CREATE INDEX IF NOT EXISTS worker_proposals_undecided_idx
        ON worker_proposals(kind, created_at, id)
        WHERE state = 'proposed';
    CREATE INDEX IF NOT EXISTS work_runs_local_shell_ended_idx
        ON work_runs(CAST(COALESCE(finished_at, created_at) AS INTEGER))
        WHERE host_id = 'local' AND shell_pid > 0;";

/// Statistics for the new indexes only: each is read once, and the planner
/// then knows how few rows a live status selects without waiting for the
/// next whole-database `ANALYZE`.
#[cfg(test)]
const ANALYZE_SQL: &str = "
    ANALYZE tasks_status_idx;
    ANALYZE tasks_open_idx;
    ANALYZE tasks_dispatch_failed_idx;
    ANALYZE work_executions_finished_at_idx;
    ANALYZE work_executions_terminal_lease_idx;
    ANALYZE worker_proposals_undecided_idx;
    ANALYZE work_runs_local_shell_ended_idx;";

#[cfg(test)]
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    apply_with_stat1_guard(conn, INDEXES_SQL, ANALYZE_SQL)
}

pub(crate) fn apply_with_stat1_guard(conn: &Connection, indexes_sql: &str, analyze_sql: &str) -> Result<()> {
    conn.execute_batch(indexes_sql)?;
    // Only analyze the new indexes if `sqlite_stat1` already exists. Running
    // `ANALYZE <index>` on a never-analyzed database would create `sqlite_stat1`
    // and suppress the full `ANALYZE` in `refresh_query_planner_stats`.
    let has_stats: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
        [],
        |row| row.get(0),
    )?;
    if has_stats {
        conn.execute_batch(analyze_sql)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn board_runtime_indexes_eliminate_temp_btrees() {
        let (dir, db) = crate::test_support::open_db();
        let conn = db.connect().unwrap();
        let plan_of = |sql: &str| -> Vec<String> {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(["probe"], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };

        let live_plan = plan_of(&crate::dispatch_helpers::QUERY_LIVE_EXECUTION_FOR_WORK_ITEM_SQL);
        assert!(
            live_plan
                .iter()
                .any(|step| step.contains("work_executions_live_work_item_idx")),
            "{live_plan:#?}"
        );
        assert!(
            live_plan.iter().all(|step| !step.contains("TEMP B-TREE")),
            "{live_plan:#?}"
        );

        let run_plan = plan_of(crate::dispatch_helpers::QUERY_LATEST_RUN_SQL);
        assert!(
            run_plan
                .iter()
                .any(|step| step.contains("COVERING INDEX work_runs_execution_latest_idx")),
            "{run_plan:#?}"
        );
        assert!(
            run_plan.iter().all(|step| !step.contains("TEMP B-TREE")),
            "{run_plan:#?}"
        );
        drop(dir);
    }
}
