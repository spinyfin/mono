//! Which runs count against OpenRouter's weekly limit, kept where an index can
//! find them.
//!
//! A run counts when its execution's driver is OpenRouter, when the driver is
//! unset and the routing decision chose OpenRouter, or when the run has
//! OpenRouter request rows. Those three facts live in three other tables, and
//! the week a run belongs to lives on the run, so no index over the source
//! tables can select "this week's OpenRouter runs". Triggers copy the answer
//! into `work_runs.openrouter_run`, and a partial index over the flagged rows,
//! keyed by end time, lets the weekly total read only the runs it needs.
use super::schema_init::table_has_column;
use super::*;

pub(super) const MIGRATION_ID: &str = "20261231_1600_openrouter_run_week_index";

pub(super) const INDEX_NAME: &str = "work_runs_openrouter_week_idx";

/// A timestamp stored as plain epoch seconds, which SQL compares exactly as
/// `parse_stored_timestamp` reads it.
macro_rules! epoch_text {
    ($run:literal, $column:literal) => {
        concat!(
            "length(",
            $run,
            $column,
            ") BETWEEN 1 AND 18 AND ",
            $run,
            $column,
            " NOT GLOB '*[^0-9]*'"
        )
    };
}

/// The end time the index is keyed by. A run that has not finished, or that
/// holds any timestamp in another form, gets the largest key, so every week
/// reads it and the caller decides (and fails closed on an unreadable value).
macro_rules! week_key {
    ($run:literal) => {
        concat!(
            "CASE WHEN ",
            epoch_text!($run, "finished_at"),
            " AND ",
            epoch_text!($run, "created_at"),
            " AND (",
            $run,
            "started_at IS NULL OR ",
            $run,
            "started_at = '' OR ",
            epoch_text!($run, "started_at"),
            ") THEN CAST(",
            $run,
            "finished_at AS INTEGER) ELSE 9223372036854775807 END"
        )
    };
}

/// Whether the `work_runs` row being updated counts as an OpenRouter run.
macro_rules! is_openrouter_run {
    () => {
        "(EXISTS (SELECT 1 FROM work_executions we
                   WHERE we.id = work_runs.execution_id
                     AND (we.driver = 'openrouter'
                          OR (we.driver IS NULL AND EXISTS (
                              SELECT 1 FROM execution_driver_decisions d
                               WHERE d.execution_id = we.id AND d.driver = 'openrouter'))))
          OR EXISTS (SELECT 1 FROM run_provider_requests r
                      WHERE r.run_id = work_runs.id AND r.gateway = 'openrouter'))"
    };
}

/// A trigger that re-derives the flag for the runs selected by `$scope`.
macro_rules! refresh_trigger {
    ($name:literal, $event:literal, $scope:literal) => {
        concat!(
            "CREATE TRIGGER IF NOT EXISTS ",
            $name,
            " AFTER ",
            $event,
            " BEGIN UPDATE work_runs SET openrouter_run = ",
            is_openrouter_run!(),
            " WHERE ",
            $scope,
            " AND openrouter_run <> ",
            is_openrouter_run!(),
            "; END;"
        )
    };
}

const TRIGGERS_SQL: &str = concat!(
    refresh_trigger!("openrouter_run_on_run_insert", "INSERT ON work_runs", "id = NEW.id"),
    refresh_trigger!(
        "openrouter_run_on_run_move",
        "UPDATE OF id, execution_id ON work_runs",
        "id = NEW.id"
    ),
    refresh_trigger!(
        "openrouter_run_on_driver",
        "UPDATE OF driver ON work_executions WHEN OLD.driver IS NOT NEW.driver",
        "execution_id = NEW.id"
    ),
    refresh_trigger!(
        "openrouter_run_on_decision_insert",
        "INSERT ON execution_driver_decisions",
        "execution_id = NEW.execution_id"
    ),
    refresh_trigger!(
        "openrouter_run_on_decision_update",
        "UPDATE OF execution_id, driver ON execution_driver_decisions",
        "execution_id IN (OLD.execution_id, NEW.execution_id)"
    ),
    refresh_trigger!(
        "openrouter_run_on_decision_delete",
        "DELETE ON execution_driver_decisions",
        "execution_id = OLD.execution_id"
    ),
    refresh_trigger!(
        "openrouter_run_on_request_insert",
        "INSERT ON run_provider_requests",
        "id = NEW.run_id"
    ),
    refresh_trigger!(
        "openrouter_run_on_request_update",
        "UPDATE OF run_id, gateway ON run_provider_requests",
        "id IN (OLD.run_id, NEW.run_id)"
    ),
    refresh_trigger!(
        "openrouter_run_on_request_delete",
        "DELETE ON run_provider_requests",
        "id = OLD.run_id"
    ),
);

/// One statement per way a run can count, over the history that predates the
/// triggers.
const BACKFILL_SQL: &str = "
    UPDATE work_runs SET openrouter_run = 1
     WHERE execution_id IN (SELECT id FROM work_executions WHERE driver = 'openrouter');
    UPDATE work_runs SET openrouter_run = 1
     WHERE execution_id IN (SELECT d.execution_id FROM execution_driver_decisions d
                              JOIN work_executions we ON we.id = d.execution_id
                             WHERE we.driver IS NULL AND d.driver = 'openrouter');
    UPDATE work_runs SET openrouter_run = 1
     WHERE id IN (SELECT run_id FROM run_provider_requests WHERE gateway = 'openrouter');";

const INDEX_SQL: &str = concat!(
    "CREATE INDEX IF NOT EXISTS work_runs_openrouter_week_idx ON work_runs(",
    week_key!(""),
    ", id) WHERE openrouter_run = 1;"
);

/// The runs the weekly total reads, as a `FROM` and `WHERE` clause. `?2` is the
/// week's start in epoch seconds. The key expression must match the index's; it
/// is qualified because `work_executions` has columns of the same names.
macro_rules! week_runs {
    ($joins:literal) => {
        concat!(
            " FROM work_runs wr INDEXED BY work_runs_openrouter_week_idx CROSS JOIN ",
            $joins,
            " WHERE wr.openrouter_run = 1 AND ",
            week_key!("wr."),
            " >= ?2"
        )
    };
}

/// The weekly total's runs. `?1` is unused here, so that both week reads take
/// the same parameters.
pub(super) const WEEK_RUNS_SQL: &str = concat!(
    "SELECT wr.id, wr.model, we.model, wr.status, wr.provider_never_reached,
            wr.created_at, wr.started_at, wr.finished_at,
            wr.input_tokens, wr.output_tokens, wr.cache_creation_tokens, wr.cache_read_tokens",
    week_runs!("work_executions we ON we.id = wr.execution_id"),
    " ORDER BY wr.id"
);

/// The request rows of those runs. `?1` is the gateway.
pub(super) const WEEK_PROVIDER_ROWS_SQL: &str = concat!(
    "SELECT p.run_id, p.serving_provider, p.requests, p.failed, p.uncosted,
            p.prompt_tokens, p.cached_tokens, p.cache_write_tokens, p.completion_tokens,
            p.reported_cost_nanos",
    week_runs!("run_provider_requests p ON p.run_id = wr.id AND p.gateway = ?1")
);

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "work_runs", "openrouter_run")? {
        conn.execute_batch("ALTER TABLE work_runs ADD COLUMN openrouter_run INTEGER NOT NULL DEFAULT 0")?;
    }
    conn.execute_batch(TRIGGERS_SQL)?;
    conn.execute_batch(BACKFILL_SQL)?;
    crate::recurring_read_indexes::apply_with_stat1_guard(conn, INDEX_SQL, &format!("ANALYZE {INDEX_NAME};"))
}

#[cfg(test)]
#[path = "openrouter_run_index_tests.rs"]
mod tests;
