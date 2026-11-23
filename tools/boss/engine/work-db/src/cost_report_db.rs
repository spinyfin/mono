//! Query layer behind `boss cost` — projects `work_runs` rows (joined
//! against their owning execution and task) into [`boss_engine_storage_values::CostRunRecord`].
//! All grouping, ranking, and pricing stays in `boss_engine::cost_report`;
//! this file's only job is the flat row fetch.
//!
//! [`WorkDb::usage_records_for_window`] is the same fetch widened for the
//! usage rows request: the launch tuple, timestamps and chain roots that
//! request groups by. NULL launch tuples are then filled once per distinct
//! execution from the same chain
//! `driver_transcript::resolve_execution_driver_slug` uses. The builders
//! live in `boss_usage_report`; this file still only fetches.
//!
//! # Every run is counted, whatever its execution binds to
//!
//! Three execution kinds do not bind to a `tasks` row: `answer_agent` (a
//! comment id), `automation_triage` (an automation id) and `pr_review_guide`
//! (a `pr_review_guide_source_comparisons.id`). Their runs record tokens like
//! any other, so every fetch here left-joins `tasks`: an inner join would drop
//! every run of these kinds from the window, top and task reports.
//!
//! A review guide is generated for one PR, and that PR belongs to a task, so
//! its spend is attributed to that task through `work_executions.owner_task_id`,
//! which the guide's execution records when it is created (the series'
//! `root_task_id`). The column belongs to the execution, so the attribution
//! lasts as long as the run does: source retention
//! (`review_guide_source_retention`) deleting the comparison row later does
//! not move the run's spend. [`execution_owned_by_any_sql`] and
//! [`execution_owned_by_sql`] are the one place that says which executions a
//! task owns. The other two kinds have no owner and stay task-less. A guide
//! execution whose owner was never recorded (a comparison already pruned
//! before the column existed) is still fetched and counted, as a run with no
//! task.
//!
//! The Sol comparison below is the exception: it compares the two arms of
//! implementation work on a PR family and keeps its own task-rooted join, so
//! guide runs are not part of its token figures.

use super::*;
use crate::progression_candidates::launch_failed_sql;
use std::sync::LazyLock;

use boss_engine_storage_values::CostRunRecord;
use boss_usage_report::{
    RecordedDriver, UsageDurationExecutionRecord, UsageDurationRunRecord, UsageExecutionRecord, UsageRunRecord,
    UsageSeriesRecords, UsageTaskRecord, UsageWindowRecords,
};

/// The executions whose spend belongs to the tasks in the JSON id array bound
/// to `task_ids_param` (for example `?1`): their own executions, plus the
/// review guides generated for their PRs (`owner_task_id`). Requires the `we`
/// alias; each arm seeks an index (`work_executions.work_item_id`, and
/// `work_executions_owner_task_idx`).
fn execution_owned_by_any_sql(task_ids_param: &str) -> String {
    format!(
        "(we.work_item_id IN (SELECT value FROM json_each({task_ids_param}))
          OR we.owner_task_id IN (SELECT value FROM json_each({task_ids_param})))"
    )
}

/// [`execution_owned_by_any_sql`] for one task id expression (a bound
/// parameter or a column such as `t.id`).
fn execution_owned_by_sql(task_id_expr: &str) -> String {
    format!("(we.work_item_id = {task_id_expr} OR we.owner_task_id = {task_id_expr})")
}

/// `FROM` clause of the `boss cost` fetches: every run with its execution,
/// and the task its spend belongs to when there is one (`t` is NULL for a run
/// with no task, which is kept).
fn cost_record_source() -> &'static str {
    "work_runs wr
     JOIN work_executions we ON we.id = wr.execution_id
     LEFT JOIN tasks t ON t.id = COALESCE(we.owner_task_id, we.work_item_id)"
}

/// `FROM` clause of the usage fetches: every run with its execution, which
/// names the owning task of a review guide.
fn usage_run_source() -> &'static str {
    "work_runs wr
     JOIN work_executions we ON we.id = wr.execution_id"
}

pub(crate) const COST_RECORD_COLUMNS: &str = "
    wr.id,
    wr.execution_id,
    COALESCE(t.id, we.work_item_id),
    t.name,
    we.kind,
    we.status,
    wr.status,
    CAST(wr.created_at AS INTEGER),
    t.short_id,
    wr.model,
    t.reasoning,
    t.effort_level,
    wr.input_tokens,
    wr.output_tokens,
    wr.cache_creation_tokens,
    wr.cache_creation_5m_tokens,
    wr.cache_creation_1h_tokens,
    wr.cache_read_tokens,
    wr.agent_active_ms,
    CAST(wr.started_at AS INTEGER),
    we.driver,
    wr.usage_unavailable,
    wr.rounds,
    wr.peak_context_tokens,
    wr.first_call_context_tokens,
    wr.compactions,
    we.model,
    CAST(wr.finished_at AS INTEGER)
";

pub(crate) fn map_cost_run_record(row: &Row) -> rusqlite::Result<CostRunRecord> {
    Ok(CostRunRecord {
        inbound_turns: None,
        run_id: row.get(0)?,
        execution_id: row.get(1)?,
        work_item_id: row.get(2)?,
        work_item_name: row.get(3)?,
        execution_kind: row.get(4)?,
        execution_status: row.get(5)?,
        run_status: row.get(6)?,
        created_at_epoch_s: row.get(7)?,
        work_item_short_id: row.get(8)?,
        model: row.get(9)?,
        reasoning: row.get(10)?,
        effort_level: row.get(11)?,
        input_tokens: row.get(12)?,
        output_tokens: row.get(13)?,
        cache_creation_tokens: row.get(14)?,
        cache_creation_5m_tokens: row.get(15)?,
        cache_creation_1h_tokens: row.get(16)?,
        cache_read_tokens: row.get(17)?,
        agent_active_ms: row.get(18)?,
        started_at_epoch_s: row.get(19)?,
        driver: row.get(20)?,
        usage_unavailable: row.get(21)?,
        rounds: row.get(22)?,
        peak_context_tokens: row.get(23)?,
        first_call_context_tokens: row.get(24)?,
        compactions: row.get(25)?,
        execution_model: row.get(26)?,
        pipeline_stage: None,
        provider_credits: None,
        finished_at_epoch_s: row.get(27)?,
    })
}

/// Reads stage provenance appended to the standard cost columns.
pub(crate) fn map_staged_cost_run_record(row: &Row) -> rusqlite::Result<CostRunRecord> {
    let mut run = map_cost_run_record(row)?;
    let role: Option<String> = row.get("review_role")?;
    let created_via: Option<String> = row.get("created_via")?;
    run.pipeline_stage = Some(
        boss_usage_report::pipeline_stage_of(&run.execution_kind, role.as_deref(), created_via.as_deref()).to_owned(),
    );
    Ok(run)
}

/// Migration id for [`USAGE_WINDOW_INDEX_SQL`].
pub(super) const USAGE_WINDOW_INDEX_MIGRATION_ID: &str = "20261123_1830_work_runs_created_at_epoch_idx";

/// Lets the window predicate below seek `work_runs` by creation time. Nothing
/// else indexes `work_runs.created_at`, so a window of a week would otherwise
/// read the whole table. The index is on the expression the predicate uses
/// (`created_at` is stored as epoch-second text) so SQLite can match them;
/// `IF NOT EXISTS` makes the migration a no-op when another change has
/// already added an equivalent index under this name.
pub(super) const USAGE_WINDOW_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS work_runs_created_at_epoch_idx ON work_runs(CAST(created_at AS INTEGER))";

pub(super) fn migrate_usage_window_index(conn: &Connection) -> Result<()> {
    conn.execute_batch(USAGE_WINDOW_INDEX_SQL)?;
    Ok(())
}

/// Migration id for [`DURATION_WINDOW_INDEX_SQL`].
pub(super) const DURATION_WINDOW_INDEX_MIGRATION_ID: &str = "20261206_0415_work_executions_duration_window_idx";

/// Lets [`duration_window_sql`] seek `work_executions` by first start (or
/// `created_at` when never started) without scanning the table.
pub(super) const DURATION_WINDOW_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS work_executions_duration_window_idx ON work_executions(CAST(COALESCE(started_at, created_at) AS INTEGER))";

pub(super) fn migrate_duration_window_index(conn: &Connection) -> Result<()> {
    conn.execute_batch(DURATION_WINDOW_INDEX_SQL)?;
    Ok(())
}

/// Migration id for [`migrate_execution_owner_task`].
pub(super) const OWNER_TASK_MIGRATION_ID: &str = "20261127_2130_execution_owner_task";

/// Adds `work_executions.owner_task_id`, the task a `pr_review_guide`
/// execution's spend belongs to (NULL for every other kind), and fills it for
/// the guide executions whose comparison still exists. A guide execution whose
/// comparison source retention already deleted keeps NULL: nothing records its
/// owner any more. Idempotent: a database that already has the column keeps it.
pub(super) fn migrate_execution_owner_task(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "work_executions", "owner_task_id")? {
        conn.execute_batch("ALTER TABLE work_executions ADD COLUMN owner_task_id TEXT")?;
    }
    conn.execute_batch(
        "UPDATE work_executions
            SET owner_task_id = (
                SELECT gs.root_task_id
                  FROM pr_review_guide_source_comparisons gc
                  JOIN pr_review_guide_source_series gs ON gs.id = gc.series_id
                 WHERE gc.id = work_executions.work_item_id)
          WHERE kind = 'pr_review_guide' AND owner_task_id IS NULL;
         CREATE INDEX IF NOT EXISTS work_executions_owner_task_idx
             ON work_executions(owner_task_id) WHERE owner_task_id IS NOT NULL;",
    )?;
    Ok(())
}

/// Run, execution and launch-tuple columns of [`UsageRunRecord`], in field
/// order of [`map_usage_run_record`]. Timestamps are cast in the projection
/// only, so the `WHERE` below matches the index expression.
static USAGE_RUN_COLUMNS: LazyLock<String> = LazyLock::new(|| {
    let error = usage_execution_error_sql();
    let launch_failed = launch_failed_sql("we");
    format!(
        "
    wr.id,
    wr.status,
    CAST(wr.created_at AS INTEGER),
    wr.host_id,
    we.id,
    we.work_item_id,
    we.kind,
    we.status,
    CAST(we.created_at AS INTEGER),
    CAST(wr.started_at AS INTEGER),
    CAST(wr.finished_at AS INTEGER),
    wr.rounds,
    wr.agent_active_ms,
    wr.model,
    wr.input_tokens,
    wr.output_tokens,
    wr.cache_creation_tokens,
    wr.cache_creation_5m_tokens,
    wr.cache_creation_1h_tokens,
    wr.cache_read_tokens,
    wr.usage_unavailable,
    CAST(we.started_at AS INTEGER),
    CAST(we.finished_at AS INTEGER),
    we.pr_url,
    we.host_id,
    we.driver,
    we.model,
    we.effort_level,
    wr.first_call_context_tokens,
    wr.first_call_cache_write_tokens,
    wr.peak_context_tokens,
    wr.compactions,
    we.experiment_arms,
    (SELECT role FROM pr_review_batch_members WHERE execution_id = we.id),
    we.owner_task_id,
    wr.tool_calls_json,
    we.run_done_outcome,
    {error},
    CASE WHEN we.status = 'abandoned' THEN (
        SELECT a.reason_code
          FROM task_status_audit a
         WHERE a.work_item_id = we.work_item_id
           AND a.property = 'execution_abandoned'
           AND a.execution_id = we.id
         ORDER BY a.id DESC
         LIMIT 1
    ) END,
    {launch_failed}
"
    )
});

fn map_launch_driver(raw: Option<String>) -> RecordedDriver {
    raw.filter(|slug| !slug.is_empty())
        .map_or(RecordedDriver::Unknown, RecordedDriver::LaunchTuple)
}

fn map_usage_run_record(row: &Row) -> rusqlite::Result<UsageRunRecord> {
    let driver = map_launch_driver(row.get(25)?);
    Ok(UsageRunRecord {
        execution_peers: Vec::new(),
        run_id: row.get(0)?,
        run_status: row.get(1)?,
        run_created_at_epoch_s: row.get(2)?,
        run_host_id: row.get(3)?,
        execution_id: row.get(4)?,
        work_item_id: row.get(5)?,
        execution_kind: row.get(6)?,
        execution_status: row.get(7)?,
        execution_created_at_epoch_s: row.get(8)?,
        run_started_at_epoch_s: row.get(9)?,
        run_finished_at_epoch_s: row.get(10)?,
        rounds: row.get(11)?,
        agent_active_ms: row.get(12)?,
        run_model: row.get(13)?,
        input_tokens: row.get(14)?,
        output_tokens: row.get(15)?,
        cache_creation_tokens: row.get(16)?,
        cache_creation_5m_tokens: row.get(17)?,
        cache_creation_1h_tokens: row.get(18)?,
        cache_read_tokens: row.get(19)?,
        usage_unavailable: row.get(20)?,
        execution_started_at_epoch_s: row.get(21)?,
        execution_finished_at_epoch_s: row.get(22)?,
        execution_pr_url: row.get(23)?,
        execution_host_id: row.get(24)?,
        driver,
        execution_model: row.get(26)?,
        execution_effort: row.get(27)?,
        execution_run_done_outcome: row.get(36)?,
        execution_error_text: row.get(37)?,
        execution_abandon_reason: row.get(38)?,
        execution_launch_failed: row.get::<_, i64>(39)? != 0,
        first_call_context_tokens: row.get(28)?,
        first_call_cache_write_tokens: row.get(29)?,
        peak_context_tokens: row.get(30)?,
        compactions: row.get(31)?,
        inbound_turns: None,
        tool_calls_json: row.get(35)?,
        provider_credits: None,
        experiment_arms: row.get(32)?,
        review_member_role: row.get(33)?,
        owning_task_id: row.get(34)?,
        experiment_family_id: None,
    })
}

/// Review guides use a comparison id rather than a task id. Resolve each
/// distinct guide once in the same snapshot, using the launch assignment rule.
fn fill_review_guide_families(conn: &Connection, runs: &mut [UsageRunRecord]) -> Result<()> {
    let mut families = HashMap::new();
    for run in runs.iter_mut().filter(|r| r.execution_kind == "pr_review_guide") {
        let family = match families.entry(run.work_item_id.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(chain_helpers::experiment_family_root(
                conn,
                &boss_protocol::ExecutionKind::PrReviewGuide,
                &run.work_item_id,
            )?),
        };
        run.experiment_family_id = Some(family.clone());
    }
    Ok(())
}

/// Fill a NULL launch tuple from [`WorkDb::get_execution_driver_slugs_lenient`],
/// once per distinct execution. That is the same chain
/// `driver_transcript::resolve_execution_driver_slug` uses, batched into a
/// handful of `IN (json_each(?))` queries instead of one
/// [`WorkDb::get_execution_driver_slug`] round-trip per execution. Calling it
/// here (after the snapshot is released) avoids holding the pooled connection
/// while that chain re-enters `WorkDb`. An error on one execution (for example
/// an unrecognised `kind` written by another engine build) is logged and
/// leaves that run's driver unknown so one bad row never makes the whole
/// window unreadable. Callers share `resolved` across token runs and duration
/// executions in one window so the same slug is not looked up twice.
fn fill_resolved_drivers_with_cache<'a>(
    db: &WorkDb,
    items: impl IntoIterator<Item = (&'a str, &'a mut RecordedDriver)>,
    resolved: &mut HashMap<String, Option<String>>,
) {
    let pending: Vec<(&'a str, &'a mut RecordedDriver)> = items
        .into_iter()
        .filter(|(execution_id, driver)| {
            driver.slug().is_none()
                && !execution_id.starts_with(coordinator_usage::COORDINATOR_EXECUTION_ID_PREFIX)
                && !execution_id.starts_with(boss_protocol::BG_COORDINATOR_EXECUTION_ID_PREFIX)
        })
        .collect();
    if pending.is_empty() {
        return;
    }
    let mut unresolved_ids: Vec<&str> = pending
        .iter()
        .map(|(execution_id, _)| *execution_id)
        .filter(|id| !resolved.contains_key(*id))
        .collect();
    unresolved_ids.sort_unstable();
    unresolved_ids.dedup();
    if !unresolved_ids.is_empty() {
        match db.get_execution_driver_slugs_lenient(&unresolved_ids) {
            Ok(batch) => resolved.extend(batch),
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "failed to batch-resolve drivers for usage report; leaving unknown"
                );
                for id in unresolved_ids {
                    resolved.entry(id.to_owned()).or_insert(None);
                }
            }
        }
    }
    for (execution_id, driver) in pending {
        *driver = match resolved
            .get(execution_id)
            .and_then(|slug| slug.as_deref())
            .filter(|slug| !slug.is_empty())
        {
            Some(slug) => RecordedDriver::Resolved(slug.to_owned()),
            None => RecordedDriver::Unknown,
        };
    }
}

/// Fill NULL launch-tuple drivers on cost records from the same chain the
/// usage rows request uses. Coordinator sessions are skipped. Callers pass
/// every record in the window before pricing or grouping by driver.
fn fill_resolved_cost_drivers(db: &WorkDb, records: &mut [CostRunRecord]) {
    if records.is_empty() {
        return;
    }
    let mut recorded: Vec<RecordedDriver> = records
        .iter()
        .map(
            |record| match record.driver.as_deref().filter(|slug| !slug.is_empty()) {
                Some(slug) => RecordedDriver::LaunchTuple(slug.to_owned()),
                None => RecordedDriver::Unknown,
            },
        )
        .collect();
    let mut resolved = HashMap::new();
    fill_resolved_drivers_with_cache(
        db,
        records
            .iter()
            .map(|record| record.execution_id.as_str())
            .zip(recorded.iter_mut()),
        &mut resolved,
    );
    for (record, driver) in records.iter_mut().zip(recorded) {
        if record.driver.as_deref().filter(|slug| !slug.is_empty()).is_none() {
            record.driver = driver.slug().map(str::to_owned);
        }
    }
}

fn cost_records_for_task_ids(conn: &Connection, task_ids: &[impl AsRef<str>]) -> Result<Vec<CostRunRecord>> {
    let source = cost_record_source();
    let owned = execution_owned_by_any_sql("?1");
    let sql = format!(
        "SELECT {COST_RECORD_COLUMNS}
         FROM {source}
         WHERE {owned}
         ORDER BY wr.created_at ASC, wr.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([query_ensure::id_array(task_ids)], map_cost_run_record)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    crate::provider_credits::attach_cost_record_credits(conn, &mut out)?;
    Ok(out)
}

/// Execution columns of [`UsageExecutionRecord`] in field order of
/// [`map_usage_execution_record`].
static USAGE_EXECUTION_COLUMNS: LazyLock<String> = LazyLock::new(|| {
    let error = usage_execution_error_sql();
    let launch_failed = launch_failed_sql("we");
    format!(
        "
    we.id,
    we.work_item_id,
    we.kind,
    we.status,
    CAST(we.created_at AS INTEGER),
    CAST(we.finished_at AS INTEGER),
    CAST(we.started_at AS INTEGER),
    we.pr_url,
    we.host_id,
    we.driver,
    we.model,
    we.effort_level,
    we.experiment_arms,
    (SELECT role FROM pr_review_batch_members WHERE execution_id = we.id),
    we.owner_task_id,
    we.run_done_outcome,
    {error},
    CASE WHEN we.status = 'abandoned' THEN (
        SELECT a.reason_code
          FROM task_status_audit a
         WHERE a.work_item_id = we.work_item_id
           AND a.property = 'execution_abandoned'
           AND a.execution_id = we.id
         ORDER BY a.id DESC
         LIMIT 1
    ) END,
    {launch_failed}
"
    )
});

fn map_duration_execution_record(row: &Row) -> rusqlite::Result<UsageDurationExecutionRecord> {
    let driver = map_launch_driver(row.get(9)?);
    Ok(UsageDurationExecutionRecord {
        execution_id: row.get(0)?,
        work_item_id: row.get(1)?,
        execution_kind: row.get(2)?,
        execution_status: row.get(3)?,
        execution_created_at_epoch_s: row.get(4)?,
        execution_finished_at_epoch_s: row.get(5)?,
        execution_started_at_epoch_s: row.get(6)?,
        execution_pr_url: row.get(7)?,
        execution_host_id: row.get(8)?,
        driver,
        execution_model: row.get(10)?,
        execution_effort: row.get(11)?,
        execution_run_done_outcome: row.get(15)?,
        execution_error_text: row.get(16)?,
        execution_abandon_reason: row.get(17)?,
        execution_launch_failed: row.get::<_, i64>(18)? != 0,
        experiment_arms: row.get(12)?,
        review_member_role: row.get(13)?,
        owning_task_id: row.get(14)?,
    })
}

fn map_duration_run_record(row: &Row) -> rusqlite::Result<UsageDurationRunRecord> {
    Ok(UsageDurationRunRecord {
        execution_id: row.get(0)?,
        run_id: row.get(1)?,
        agent_active_ms: row.get(2)?,
        active_time_complete: None,
    })
}

pub(crate) fn duration_window_sql() -> String {
    format!(
        "SELECT {execution_columns}
         FROM work_executions we
         WHERE CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) >= ?1
           AND CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) < ?2
         ORDER BY CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) ASC, we.id ASC",
        execution_columns = *USAGE_EXECUTION_COLUMNS
    )
}

fn map_usage_execution_record(row: &Row) -> rusqlite::Result<UsageExecutionRecord> {
    UsageExecutionRecord::try_from(map_duration_execution_record(row)?)
        .map_err(|_| rusqlite::Error::InvalidColumnType(5, "finished_at".to_owned(), rusqlite::types::Type::Null))
}

/// Lean task projection for the series builder: omits the per-task all-time
/// run-count subquery that only `boss cost rows` needs (`runs_outside_window`).
const USAGE_SERIES_TASK_COLUMNS: &str = "
    t.id,
    t.name,
    t.kind,
    t.status,
    t.product_id,
    t.short_id,
    p.name,
    t.project_id,
    pr.name,
    t.pr_url,
    CAST(t.completed_at AS INTEGER),
    t.reasoning,
    t.effort_level,
    0,
    t.created_via
";

/// Task columns of [`UsageTaskRecord`] in field order of [`map_usage_task_record`],
/// ending with the task's all-time run count. The count covers the same runs
/// the window attributes to the task: its own executions' and those of the
/// review guides generated for its PR.
fn usage_task_columns() -> String {
    let owned_by_task = execution_owned_by_sql("t.id");
    format!(
        "
    t.id,
    t.name,
    t.kind,
    t.status,
    t.product_id,
    t.short_id,
    p.name,
    t.project_id,
    pr.name,
    t.pr_url,
    CAST(t.completed_at AS INTEGER),
    t.reasoning,
    t.effort_level,
    (SELECT COUNT(*)
       FROM work_executions we
       JOIN work_runs wr ON wr.execution_id = we.id
      WHERE {owned_by_task}),
    t.created_via
"
    )
}

fn map_usage_task_record(row: &Row, roots: &HashMap<String, String>) -> rusqlite::Result<UsageTaskRecord> {
    let task_id: String = row.get(0)?;
    let chain_root_id = roots.get(&task_id).cloned().unwrap_or_else(|| task_id.clone());
    Ok(UsageTaskRecord {
        created_via: row.get(14)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        status: row.get(3)?,
        product_id: row.get(4)?,
        chain_root_id,
        run_count_all_time: row.get(13)?,
        short_id: row.get(5)?,
        product_name: row.get(6)?,
        project_id: row.get(7)?,
        project_name: row.get(8)?,
        pr_url: row.get(9)?,
        completed_at_epoch_s: row.get(10)?,
        reasoning: row.get(11)?,
        effort_level: row.get(12)?,
        task_id,
    })
}

#[cfg(test)]
#[test]
fn cost_row_mapping_preserves_every_owned_field_and_null() {
    let conn = Connection::open_in_memory().unwrap();
    let record: boss_engine_storage_values::CostRunRecord = conn
        .query_row(
            "SELECT 'run-a', 'exec-a', 'task-a', 'Work name', 'task_implementation',
                    'completed', 'orphaned', 100, 42, 'model-a', 'high', 'medium',
                    0, 11, 12, 5, 7, 13, 14, 99, 'grok', NULL, 2, 80, 60, 1, 'launch-model', 120",
            [],
            map_cost_run_record,
        )
        .unwrap();
    let builder: boss_engine_storage_values::CostRunRecordBuilder =
        boss_engine_storage_values::CostRunRecord::builder();
    let expected = builder
        .run_id("run-a")
        .execution_id("exec-a")
        .work_item_id("task-a")
        .work_item_name("Work name")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("orphaned")
        .created_at_epoch_s(100)
        .work_item_short_id(42)
        .model("model-a")
        .reasoning("high")
        .effort_level("medium")
        .input_tokens(0)
        .output_tokens(11)
        .cache_creation_tokens(12)
        .cache_creation_5m_tokens(5)
        .cache_creation_1h_tokens(7)
        .cache_read_tokens(13)
        .agent_active_ms(14)
        .started_at_epoch_s(99)
        .driver("grok")
        .rounds(2)
        .peak_context_tokens(80)
        .first_call_context_tokens(60)
        .compactions(1)
        .execution_model("launch-model")
        .finished_at_epoch_s(120)
        .build();
    assert_eq!(record, expected);

    let absent = conn
        .query_row(
            "SELECT 'run-a', 'exec-a', 'task-a', NULL, 'task_implementation',
                    'completed', 'orphaned', 100, NULL, NULL, NULL, NULL,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL",
            [],
            map_cost_run_record,
        )
        .unwrap();
    assert_eq!(
        absent,
        CostRunRecord::builder()
            .run_id("run-a")
            .execution_id("exec-a")
            .work_item_id("task-a")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("orphaned")
            .created_at_epoch_s(100)
            .build(),
        "a run with no task keeps a NULL name"
    );
}

/// Filter and ordering options for [`WorkDb::run_records`].
#[derive(Debug, Clone, Default, bon::Builder)]
pub struct RunQueryFilter<'a> {
    pub since_epoch_s: Option<i64>,
    pub until_epoch_s: Option<i64>,
    pub driver: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub status: Option<&'a str>,
    pub work_item_id: Option<&'a str>,
    pub limit: Option<u32>,
    #[builder(default)]
    pub newest_first: bool,
    /// When true, drop runs whose execution is not bound to a `tasks` row
    /// (`INNER JOIN`). `boss cost` sets this so window/top stay task-only;
    /// `boss runs list` leaves it off so answer-agent, automation-triage,
    /// and review-guide runs appear.
    #[builder(default)]
    pub require_task: bool,
}

fn compose_run_records_sql(filter: &RunQueryFilter<'_>) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();

    if let Some(since) = filter.since_epoch_s {
        values.push(since.into());
        clauses.push(format!("CAST(wr.created_at AS INTEGER) >= ?{}", values.len()));
    }
    if let Some(until) = filter.until_epoch_s {
        values.push(until.into());
        clauses.push(format!("CAST(wr.created_at AS INTEGER) < ?{}", values.len()));
    }
    if let Some(driver) = filter.driver {
        values.push(driver.to_owned().into());
        clauses.push(format!("we.driver = ?{}", values.len()));
    }
    if let Some(kind) = filter.kind {
        values.push(kind.to_owned().into());
        clauses.push(format!("we.kind = ?{}", values.len()));
    }
    if let Some(status) = filter.status {
        values.push(status.to_owned().into());
        clauses.push(format!("wr.status = ?{}", values.len()));
    }
    if let Some(work_item_id) = filter.work_item_id {
        values.push(work_item_id.to_owned().into());
        clauses.push(format!("we.work_item_id = ?{}", values.len()));
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let order_sql = if filter.newest_first {
        "ORDER BY CAST(wr.created_at AS INTEGER) DESC, wr.id DESC"
    } else {
        "ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC"
    };
    let limit_sql = if let Some(limit) = filter.limit {
        values.push(i64::from(limit).into());
        format!("LIMIT ?{}", values.len())
    } else {
        String::new()
    };
    let task_join = if filter.require_task {
        "JOIN tasks t ON t.id = we.work_item_id"
    } else {
        "LEFT JOIN tasks t ON t.id = we.work_item_id"
    };

    let sql = format!(
        "SELECT {COST_RECORD_COLUMNS}
         FROM work_runs wr
         JOIN work_executions we ON we.id = wr.execution_id
         {task_join}
         {where_sql}
         {order_sql}
         {limit_sql}"
    );
    (sql, values)
}

fn compose_run_records_sql(filter: &RunQueryFilter<'_>) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();

    if let Some(since) = filter.since_epoch_s {
        values.push(since.into());
        clauses.push(format!("CAST(wr.created_at AS INTEGER) >= ?{}", values.len()));
    }
    if let Some(until) = filter.until_epoch_s {
        values.push(until.into());
        clauses.push(format!("CAST(wr.created_at AS INTEGER) < ?{}", values.len()));
    }
    if let Some(driver) = filter.driver {
        values.push(driver.to_owned().into());
        clauses.push(format!("we.driver = ?{}", values.len()));
    }
    if let Some(kind) = filter.kind {
        values.push(kind.to_owned().into());
        clauses.push(format!("we.kind = ?{}", values.len()));
    }
    if let Some(status) = filter.status {
        values.push(status.to_owned().into());
        clauses.push(format!("wr.status = ?{}", values.len()));
    }
    if let Some(work_item_id) = filter.work_item_id {
        values.push(work_item_id.to_owned().into());
        clauses.push(execution_owned_by_sql(&format!("?{}", values.len())));
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let order_sql = if filter.newest_first {
        "ORDER BY CAST(wr.created_at AS INTEGER) DESC, wr.id DESC"
    } else {
        "ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC"
    };
    let limit_sql = if let Some(limit) = filter.limit {
        values.push(i64::from(limit).into());
        format!("LIMIT ?{}", values.len())
    } else {
        String::new()
    };

    let source = cost_record_source();
    let sql = format!(
        "SELECT {COST_RECORD_COLUMNS}
         FROM {source}
         {where_sql}
         {order_sql}
         {limit_sql}"
    );
    (sql, values)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Shared query over `work_runs` joined with `work_executions` and
    /// (optionally) `tasks`, including runs whose execution is not bound to a
    /// task (answer agent, automation triage). Backs `boss runs list`.
    pub fn run_records(&self, filter: &RunQueryFilter<'_>) -> Result<Vec<CostRunRecord>> {
        let conn = self.connect()?;
        let (sql, values) = compose_run_records_sql(filter);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values.iter()), map_cost_run_record)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Every `work_runs` row whose spend belongs to the task `work_item_id`,
    /// oldest first: the runs of its own executions and of the review guides
    /// generated for its PR. Backs `boss cost task <id>`.
    pub fn cost_records_for_work_item(&self, work_item_id: &str) -> Result<Vec<CostRunRecord>> {
        let mut out = {
            let conn = self.connect()?;
            cost_records_for_task_ids(&conn, &[work_item_id])?
        };
        self.resolve_cost_record_drivers(&mut out);
        Ok(out)
    }

    /// [`Self::cost_records_for_work_item`] widened to the item and every revision
    /// task in its chain, with the number of revision tasks folded in. A
    /// revision's own review guides count with it. Backs the app's per-item cost
    /// section, which reports what the item cost all in.
    ///
    /// The walk includes tombstoned revisions: archiving a pending revision
    /// does not un-spend its tokens, and a descendant reachable only through
    /// a tombstone still belongs to the lifetime total.
    pub fn cost_records_for_work_item_with_revisions(&self, work_item_id: &str) -> Result<(Vec<CostRunRecord>, u32)> {
        let (mut out, revisions) = {
            let conn = self.connect()?;
            let mut task_ids = vec![work_item_id.to_owned()];
            task_ids.extend(chain_helpers::collect_chain_revision_ids_including_deleted(
                &conn,
                work_item_id,
            )?);
            let revisions = u32::try_from(task_ids.len() - 1).unwrap_or(u32::MAX);
            let out = cost_records_for_task_ids(&conn, &task_ids)?;
            (out, revisions)
        };
        self.resolve_cost_record_drivers(&mut out);
        Ok((out, revisions))
    }

    /// Fill NULL launch-tuple drivers on `records` from the same chain the
    /// usage rows request uses. Coordinator sessions are skipped. Pass
    /// every record in the window before pricing or grouping by driver.
    pub fn resolve_cost_record_drivers(&self, records: &mut [CostRunRecord]) {
        fill_resolved_cost_drivers(self, records);
    }

    /// Every `work_runs` row created in `[since_epoch_s, until_epoch_s)`
    /// with its execution, launch tuple and task context, for the usage rows
    /// request. A review guide run carries the task that owns its PR as
    /// `owning_task_id`. Executions with no task at all (answer agent,
    /// automation triage) are kept; the task list simply has no entry for
    /// them. The task list carries each referenced task plus its
    /// chain root, so a root with no run of its own in the window is available
    /// to nest its revisions under. Chain roots come from the same walk the
    /// rest of the engine uses. All of it is read in one snapshot. After the
    /// snapshot is released, executions whose launch tuple is NULL are
    /// resolved in one batched lookup via [`Self::get_execution_driver_slugs_lenient`].
    pub fn usage_records_for_window(&self, since_epoch_s: i64, until_epoch_s: i64) -> Result<UsageWindowRecords> {
        let mut runs;
        let mut duration_executions;
        let duration_runs;
        let tasks;
        {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            let run_source = usage_run_source();
            let sql = format!(
                "SELECT {run_columns}
                 FROM {run_source}
                 WHERE CAST(wr.created_at AS INTEGER) >= ?1 AND CAST(wr.created_at AS INTEGER) < ?2
                 ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC",
                run_columns = *USAGE_RUN_COLUMNS
            );
            runs = tx
                .prepare(&sql)?
                .query_map(params![since_epoch_s, until_epoch_s], map_usage_run_record)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            runs.extend(coordinator_usage::query_coordinator_usage_records(
                &tx,
                since_epoch_s,
                until_epoch_s,
            )?);

            duration_executions = tx
                .prepare(&duration_window_sql())?
                .query_map(params![since_epoch_s, until_epoch_s], map_duration_execution_record)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let duration_ids: Vec<&str> = duration_executions.iter().map(|e| e.execution_id.as_str()).collect();
            duration_runs = if duration_ids.is_empty() {
                Vec::new()
            } else {
                tx.prepare(
                    "SELECT wr.execution_id, wr.id, wr.agent_active_ms
                     FROM work_runs wr
                     WHERE wr.execution_id IN (SELECT value FROM json_each(?1))
                     ORDER BY wr.id",
                )?
                .query_map([query_ensure::id_array(&duration_ids)], map_duration_run_record)?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };

            let mut work_item_ids: Vec<&str> = runs
                .iter()
                .filter(|run| !boss_protocol::is_coordinator_usage_kind(&run.execution_kind))
                .map(UsageRunRecord::task_key)
                .collect();
            work_item_ids.extend(duration_executions.iter().map(UsageDurationExecutionRecord::task_key));
            work_item_ids.sort_unstable();
            work_item_ids.dedup();
            let roots = chain_helpers::chain_roots(&tx, &work_item_ids)?;
            let mut task_ids: Vec<&str> = work_item_ids.clone();
            task_ids.extend(roots.values().map(String::as_str));
            task_ids.sort_unstable();
            task_ids.dedup();

            let task_columns = usage_task_columns();
            let sql = format!(
                "SELECT {task_columns}
                 FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 LEFT JOIN projects pr ON pr.id = t.project_id
                 WHERE t.id IN (SELECT value FROM json_each(?1))
                 ORDER BY t.id"
            );
            tasks = tx
                .prepare(&sql)?
                .query_map([query_ensure::id_array(&task_ids)], |row| {
                    map_usage_task_record(row, &roots)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            fill_execution_peers(&tx, &mut runs)?;
            fill_review_guide_families(&tx, &mut runs)?;
            crate::provider_credits::attach_usage_record_credits(&tx, &mut runs)?;
            tx.commit()?;
        }
        let mut resolved: HashMap<String, Option<String>> = HashMap::new();
        fill_resolved_drivers_with_cache(
            self,
            runs.iter_mut().map(|run| (run.execution_id.as_str(), &mut run.driver)),
            &mut resolved,
        );
        fill_resolved_drivers_with_cache(
            self,
            duration_executions
                .iter_mut()
                .map(|execution| (execution.execution_id.as_str(), &mut execution.driver)),
            &mut resolved,
        );
        Ok(UsageWindowRecords {
            runs,
            tasks,
            duration_executions,
            duration_runs,
        })
    }

    /// Everything the series builder needs for `[since_epoch_s, until_epoch_s)`,
    /// read in one snapshot:
    ///
    /// * every `work_runs` row created in `[since, until)` (seeking
    ///   `work_runs_created_at_epoch_idx`),
    /// * every `work_executions` row with `finished_at` in `[since, until)`
    ///   (for `executions_completed` and `distinct_prs`),
    /// * out-of-window runs of those finished executions (attribution only:
    ///   model, host, coverage for grouping/filters — not bucket measurement),
    /// * every chain-root task with `completed_at` in `[since, until)`, all of
    ///   its descendant revisions (including legacy nested chains), and any
    ///   out-of-window runs belonging to those chains so `tasks_completed_cost`
    ///   carries the full inclusive cost whenever spent, and
    /// * the task context (with resolved `chain_root_id`) for every referenced
    ///   task.
    ///
    /// After the snapshot is released, NULL launch-tuple drivers are resolved
    /// in one batched lookup across both runs and finished executions.
    pub fn usage_series_records_for_window(
        &self,
        since_epoch_s: i64,
        until_epoch_s: i64,
    ) -> Result<UsageSeriesRecords> {
        let mut runs;
        let mut finished_executions;
        let tasks;
        {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;

            let run_source = usage_run_source();
            let run_sql = format!(
                "SELECT {run_columns}
                 FROM {run_source}
                 WHERE CAST(wr.created_at AS INTEGER) >= ?1 AND CAST(wr.created_at AS INTEGER) < ?2
                 ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC",
                run_columns = *USAGE_RUN_COLUMNS
            );
            runs = tx
                .prepare(&run_sql)?
                .query_map(params![since_epoch_s, until_epoch_s], map_usage_run_record)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            runs.extend(coordinator_usage::query_coordinator_usage_records(
                &tx,
                since_epoch_s,
                until_epoch_s,
            )?);

            let exec_sql = format!(
                "SELECT {execution_columns}
                 FROM work_executions we
                 WHERE we.finished_at IS NOT NULL
                   AND CAST(we.finished_at AS INTEGER) >= ?1
                   AND CAST(we.finished_at AS INTEGER) < ?2
                 ORDER BY CAST(we.finished_at AS INTEGER) ASC, we.id ASC",
                execution_columns = *USAGE_EXECUTION_COLUMNS
            );
            finished_executions = tx
                .prepare(&exec_sql)?
                .query_map(params![since_epoch_s, until_epoch_s], map_usage_execution_record)?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            // Runs of in-window finished executions that started before `since`
            // (or after `until`) so grouping by model/coverage/host uses the
            // observed latest run, not the launch alias. These are not added
            // to bucket measurement; the builder keeps measurement on
            // `wr.created_at` in `[since, until)`.
            //
            // Executions created before `since` may have runs on either side
            // of the window, so they are fetched by id. Executions created at
            // or after `since` cannot have a run before `since` (a run cannot
            // predate its execution), so only their runs at or after `until`
            // can be missing; those come from the index-seeked
            // `created_at >= until` range below, which is empty when `until`
            // is now. Binding tens of thousands of in-window ids into
            // `json_each` looking for an empty out-of-window set is what
            // pushed 7d/30d series past the 150 ms budget.
            if !finished_executions.is_empty() {
                let mut exec_ids: Vec<&str> = finished_executions
                    .iter()
                    .filter(|exec| exec.execution_created_at_epoch_s < since_epoch_s)
                    .map(|exec| exec.execution_id.as_str())
                    .collect();
                exec_ids.sort_unstable();
                exec_ids.dedup();
                if !exec_ids.is_empty() {
                    let extra_exec_run_sql = format!(
                        "SELECT {run_columns}
                         FROM {run_source}
                         WHERE we.id IN (SELECT value FROM json_each(?1))
                           AND (CAST(wr.created_at AS INTEGER) < ?2 OR CAST(wr.created_at AS INTEGER) >= ?3)
                         ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC",
                        run_columns = *USAGE_RUN_COLUMNS
                    );
                    let extra_exec_runs = tx
                        .prepare(&extra_exec_run_sql)?
                        .query_map(
                            params![query_ensure::id_array(&exec_ids), since_epoch_s, until_epoch_s],
                            map_usage_run_record,
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    runs.extend(extra_exec_runs);
                }
                let mut newer_exec_ids: Vec<&str> = finished_executions
                    .iter()
                    .filter(|exec| exec.execution_created_at_epoch_s >= since_epoch_s)
                    .map(|exec| exec.execution_id.as_str())
                    .collect();
                newer_exec_ids.sort_unstable();
                newer_exec_ids.dedup();
                if !newer_exec_ids.is_empty() {
                    let late = late_usage_runs(&tx, until_epoch_s, &newer_exec_ids, &[])?;
                    runs.extend(late);
                }
            }

            // All chain-root tasks completed in [since, until) plus every
            // descendant revision in their chains. `UNION` deduplicates and
            // guards against cycles.
            let chain_members: Vec<(String, String, i64)> = tx
                .prepare(
                    "WITH RECURSIVE chain(task_id, root_id) AS (
                         SELECT t.id, t.id
                         FROM tasks t
                         WHERE t.completed_at IS NOT NULL
                           AND CAST(t.completed_at AS INTEGER) >= ?1
                           AND CAST(t.completed_at AS INTEGER) < ?2
                           AND t.kind != 'revision'
                         UNION
                         SELECT r.id, c.root_id
                         FROM tasks r
                         JOIN chain c ON r.parent_task_id = c.task_id
                         WHERE r.kind = 'revision'
                     )
                     SELECT chain.task_id, chain.root_id, CAST(t.created_at AS INTEGER)
                     FROM chain
                     JOIN tasks t ON t.id = chain.task_id",
                )?
                .query_map(params![since_epoch_s, until_epoch_s], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            if !chain_members.is_empty() {
                // A member created before `since` may have runs on either side
                // of the window (a root completed this week whose own run is
                // 40 days old), so it is fetched by id. A member created at or
                // after `since` cannot have a run before `since`, but it can
                // have runs at or after `until` (for example a post-merge
                // review of an already-done root in a window that ended in the
                // past); those come from the `created_at >= until` range below.
                let mut chain_task_ids: Vec<&str> = chain_members
                    .iter()
                    .filter(|(_, _, created_at)| *created_at < since_epoch_s)
                    .map(|(id, _, _)| id.as_str())
                    .collect();
                chain_task_ids.sort_unstable();
                chain_task_ids.dedup();
                if !chain_task_ids.is_empty() {
                    let owned = execution_owned_by_any_sql("?1");
                    let extra_run_sql = format!(
                        "SELECT {run_columns}
                         FROM {run_source}
                         WHERE {owned}
                           AND (CAST(wr.created_at AS INTEGER) < ?2 OR CAST(wr.created_at AS INTEGER) >= ?3)
                         ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC",
                        run_columns = *USAGE_RUN_COLUMNS
                    );
                    let extra_runs = tx
                        .prepare(&extra_run_sql)?
                        .query_map(
                            params![query_ensure::id_array(&chain_task_ids), since_epoch_s, until_epoch_s],
                            map_usage_run_record,
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    runs.extend(extra_runs);
                }
                let mut newer_member_ids: Vec<&str> = chain_members
                    .iter()
                    .filter(|(_, _, created_at)| *created_at >= since_epoch_s)
                    .map(|(id, _, _)| id.as_str())
                    .collect();
                newer_member_ids.sort_unstable();
                newer_member_ids.dedup();
                if !newer_member_ids.is_empty() {
                    let late = late_usage_runs(&tx, until_epoch_s, &[], &newer_member_ids)?;
                    runs.extend(late);
                }
            }

            // The by-id and late-range fetches can overlap (an old chain member
            // whose execution is newer than `since`); keep each run once.
            let mut seen_runs = std::collections::HashSet::new();
            runs.retain(|run| seen_runs.insert(run.run_id.clone()));

            let mut work_item_ids: Vec<&str> = runs
                .iter()
                .map(UsageRunRecord::task_key)
                .chain(finished_executions.iter().map(UsageExecutionRecord::task_key))
                .chain(chain_members.iter().map(|(id, _, _)| id.as_str()))
                .chain(chain_members.iter().map(|(_, root, _)| root.as_str()))
                .collect();
            work_item_ids.sort_unstable();
            work_item_ids.dedup();

            let mut roots = chain_helpers::chain_roots(&tx, &work_item_ids)?;
            for (task_id, root_id, _) in &chain_members {
                roots.entry(task_id.clone()).or_insert_with(|| root_id.clone());
            }
            let mut task_ids: Vec<&str> = work_item_ids;
            task_ids.extend(roots.values().map(String::as_str));
            task_ids.sort_unstable();
            task_ids.dedup();

            let task_sql = format!(
                "SELECT {USAGE_SERIES_TASK_COLUMNS}
                 FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 LEFT JOIN projects pr ON pr.id = t.project_id
                 WHERE t.id IN (SELECT value FROM json_each(?1))
                 ORDER BY t.id"
            );
            tasks = tx
                .prepare(&task_sql)?
                .query_map([query_ensure::id_array(&task_ids)], |row| {
                    map_usage_task_record(row, &roots)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            fill_execution_peers(&tx, &mut runs)?;
            fill_review_guide_families(&tx, &mut runs)?;
            crate::provider_credits::attach_usage_record_credits(&tx, &mut runs)?;
            tx.commit()?;
        }
        let mut resolved: HashMap<String, Option<String>> = HashMap::new();
        fill_resolved_drivers_with_cache(
            self,
            runs.iter_mut()
                .map(|run| (run.execution_id.as_str(), &mut run.driver))
                .chain(
                    finished_executions
                        .iter_mut()
                        .map(|exec| (exec.execution_id.as_str(), &mut exec.driver)),
                ),
            &mut resolved,
        );
        Ok(UsageSeriesRecords {
            runs,
            finished_executions,
            tasks,
        })
    }

    /// Every `work_runs` row and coordinator usage slice created in
    /// `[since_epoch_s, until_epoch_s)`, oldest first, including the runs of
    /// executions that have no task. Backs both `boss cost window`
    /// (aggregated further by the caller) and `boss cost top` (ranked further
    /// by the caller).
    pub fn cost_records_for_window(&self, since_epoch_s: i64, until_epoch_s: i64) -> Result<Vec<CostRunRecord>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let source = cost_record_source();
        let sql = format!(
            "SELECT {COST_RECORD_COLUMNS}
             FROM {source}
             WHERE CAST(wr.created_at AS INTEGER) >= ?1 AND CAST(wr.created_at AS INTEGER) < ?2
             ORDER BY wr.created_at ASC, wr.id ASC"
        );
        let mut out = tx
            .prepare(&sql)?
            .query_map(params![since_epoch_s, until_epoch_s], map_cost_run_record)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.extend(coordinator_usage::query_coordinator_cost_records(
            &tx,
            since_epoch_s,
            until_epoch_s,
        )?);
        crate::provider_credits::attach_cost_record_credits(&tx, &mut out)?;
        tx.commit()?;
        out.sort_by(|a, b| {
            a.created_at_epoch_s
                .cmp(&b.created_at_epoch_s)
                .then_with(|| a.run_id.cmp(&b.run_id))
        });
        Ok(out)
    }
}

mod sol_report_db {
    //! Fetch complete PR families in a consistent snapshot for the Sol comparison.
    use super::{COST_RECORD_COLUMNS, map_staged_cost_run_record};
    use crate::*;
    use boss_engine_storage_values::SolPrRecord;

    #[work_db_boundary::instrument]
    impl WorkDb {
        pub fn sol_comparison_records(&self) -> Result<Vec<SolPrRecord>> {
            self.sol_comparison_records_in_window(None, None)
        }

        pub fn sol_comparison_records_in_window(
            &self,
            since: Option<i64>,
            until: Option<i64>,
        ) -> Result<Vec<SolPrRecord>> {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            let family = chain_helpers::cycle_root_walk_cte("1=1");
            let sql = format!(
                "{family},
            first_launches AS (
                SELECT roots.cycle_root_id, MIN(CAST(COALESCE(e.started_at,e.created_at) AS INTEGER)) AS first_launch
                FROM work_executions e
                JOIN roots ON roots.task_id=e.work_item_id
                WHERE e.model IS NOT NULL
                GROUP BY roots.cycle_root_id
            )
            SELECT roots.cycle_root_id, d.arm, CAST(COALESCE(e.started_at,e.created_at) AS INTEGER)
            FROM execution_sol_decisions d
            JOIN work_executions e ON e.id=d.execution_id
            JOIN roots ON roots.task_id=e.work_item_id
            JOIN tasks root ON root.id=roots.cycle_root_id
            JOIN first_launches fl ON fl.cycle_root_id=roots.cycle_root_id
            WHERE d.eligible=1 AND e.model IS NOT NULL AND root.pr_url IS NOT NULL
              AND fl.first_launch IS NOT NULL
              AND (?1 IS NULL OR fl.first_launch >= ?1)
              AND (?2 IS NULL OR fl.first_launch < ?2)
            ORDER BY CAST(COALESCE(e.started_at,e.created_at) AS INTEGER), d.rowid"
            );
            let enrolled = tx
                .prepare(&sql)?
                .query_map(params![since, until], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut seen = std::collections::HashSet::new();
            let mut in_window = Vec::new();
            for (root, arm, enrolled_at) in enrolled {
                if seen.insert(root.clone()) {
                    in_window.push((root, arm, enrolled_at));
                }
            }
            if in_window.is_empty() {
                tx.commit()?;
                return Ok(Vec::new());
            }
            let root_ids: Vec<&str> = in_window.iter().map(|(root, _, _)| root.as_str()).collect();
            let mut families: std::collections::HashMap<_, _> =
                crate::family_outcomes::read_family_outcomes_for_roots(&tx, &root_ids, false)?
                    .into_iter()
                    .filter(|f| f.exclusion.is_none())
                    .map(|f| (f.family_root.clone(), f))
                    .collect();
            // Only verdicts the engine acted on count; dropped-duplicate and
            // stale-head passes repeat findings already counted or superseded.
            let accepted = review_verdicts::INFORMATIVE_GATE_OUTCOMES
                .iter()
                .map(|outcome| format!("'{outcome}'"))
                .collect::<Vec<_>>()
                .join(",");
            let family = driver_allocation::sol_selection::family_cte();
            let mut records = Vec::with_capacity(in_window.len());
            for (root, arm, enrolled_at) in in_window {
                let (ci, merged_at): (Option<String>, Option<String>) = tx
                    .query_row(
                        "SELECT first_ci,merged_at FROM sol_pr_outcomes WHERE work_item_id=?1",
                        [&root],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                    .unwrap_or_default();
                let revisions: u64 = tx.query_row(
                    &format!(
                        "{family}
                SELECT COUNT(*) FROM roots JOIN tasks t ON t.id=roots.task_id
                WHERE roots.cycle_root_id=?1 AND t.kind='revision'
                  AND EXISTS (SELECT 1 FROM work_executions e WHERE e.work_item_id=t.id AND e.model IS NOT NULL
                    AND CAST(COALESCE(e.started_at,e.created_at) AS INTEGER)>=?3
                    AND (?2 IS NULL OR CAST(COALESCE(e.started_at,e.created_at) AS INTEGER)<=CAST(?2 AS INTEGER)))"
                    ),
                    params![root, merged_at, enrolled_at],
                    |r| r.get(0),
                )?;
                let findings: u64 = tx.query_row(
                    &format!(
                        "{family}
                SELECT COALESCE(SUM(v.findings_count),0) FROM pr_review_verdicts v
                JOIN roots ON roots.task_id=v.work_item_id WHERE roots.cycle_root_id=?1
                AND v.gate_outcome IN ({accepted})
                AND CAST(v.created_at AS INTEGER)>=?3
                AND (?2 IS NULL OR CAST(v.created_at AS INTEGER)<=CAST(?2 AS INTEGER))"
                    ),
                    params![root, merged_at, enrolled_at],
                    |r| r.get(0),
                )?;
                let runs = tx
                    .prepare(&format!(
                        "{family}
                SELECT {COST_RECORD_COLUMNS},
                    (SELECT role FROM pr_review_batch_members WHERE execution_id = we.id) AS review_role,
                    t.created_via
                FROM work_runs wr
                JOIN work_executions we ON we.id=wr.execution_id
                JOIN tasks t ON t.id=we.work_item_id
                JOIN roots ON roots.task_id=t.id
                WHERE roots.cycle_root_id=?1
                AND CAST(wr.created_at AS INTEGER)>=?3
                AND (?2 IS NULL OR CAST(wr.created_at AS INTEGER)<=CAST(?2 AS INTEGER))"
                    ))?
                    .query_map(params![root, merged_at, enrolled_at], map_staged_cost_run_record)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                records.push(SolPrRecord {
                    family: families.remove(&root),
                    arm,
                    merged: merged_at.is_some(),
                    revisions,
                    findings,
                    runs,
                    first_ci: ci.as_deref().map(|state| state == "success"),
                });
            }
            tx.commit()?;
            drop(conn);
            for record in &mut records {
                self.resolve_cost_record_drivers(&mut record.runs);
            }
            Ok(records)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
        use boss_engine_effort::sol::{ASTRA_MODEL, SOL_MODEL};

        fn measured_run(db: &WorkDb, execution: &WorkExecution, model: &str, tokens: i64, time: i64) {
            db.record_execution_launch_config(&execution.id, "codex", model, None)
                .unwrap();
            let run = db
                .create_run(
                    boss_protocol::CreateRunInput::builder()
                        .execution_id(&execution.id)
                        .agent_id("worker")
                        .status("completed")
                        .build(),
                )
                .unwrap();
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET created_at=?2,started_at=?2,status='completed' WHERE id=?1",
                params![execution.id, time.to_string()],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_runs SET model=?2,input_tokens=?3,output_tokens=0,created_at=?4 WHERE id=?1",
                params![run.id, model, tokens, time.to_string()],
            )
            .unwrap();
        }

        #[test]
        fn family_enrolled_through_a_revision_is_not_charged_earlier_ineligible_work() {
            let (_dir, db) = open_db();
            let product = create_product(&db);
            db.set_codex_sol_percentage(100).unwrap();
            let root = create_test_chore(&db, &product, "medium root");
            let original = create_ready_chore_execution(&db, &root.id);
            db.select_codex_sol_model(&original.id, false, ASTRA_MODEL).unwrap();
            measured_run(&db, &original, ASTRA_MODEL, 1000, 5);
            let fix = create_test_chore(&db, &product, "ci fix");
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET kind='revision',parent_task_id=?2 WHERE id=?1",
                params![fix.id, root.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET pr_url='https://github.com/org/repo/pull/9' WHERE id=?1",
                [&root.id],
            )
            .unwrap();
            drop(conn);
            let fix_execution = create_ready_chore_execution(&db, &fix.id);
            assert_eq!(
                db.select_codex_sol_model(&fix_execution.id, true, ASTRA_MODEL).unwrap(),
                SOL_MODEL
            );
            measured_run(&db, &fix_execution, SOL_MODEL, 50, 20);
            let records = db.sol_comparison_records().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].arm, "sol");
            assert_eq!(records[0].revisions, 1);
            assert_eq!(records[0].runs.len(), 1);
            assert_eq!(records[0].runs[0].input_tokens, Some(50));
            // Bounds use the family's first launch (5), not its eligible revision (20).
            assert_eq!(db.sol_comparison_records_in_window(Some(5), Some(6)).unwrap().len(), 1);
            assert!(
                db.sol_comparison_records_in_window(Some(6), Some(21))
                    .unwrap()
                    .is_empty()
            );
            assert!(db.sol_comparison_records_in_window(None, Some(5)).unwrap().is_empty());
            assert_eq!(db.sol_comparison_records_in_window(Some(5), None).unwrap().len(), 1);
        }

        #[test]
        fn sol_runs_resolve_stage_provenance_and_historical_drivers() {
            let (_dir, db) = open_db();
            let product = create_product(&db);
            db.set_codex_sol_percentage(100).unwrap();
            let root = create_test_chore(&db, &product, "root");
            let first = create_ready_chore_execution(&db, &root.id);
            db.select_codex_sol_model(&first.id, true, ASTRA_MODEL).unwrap();
            measured_run(&db, &first, SOL_MODEL, 100, 10);
            let revision = create_test_chore(&db, &product, "review revision");
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET pr_url='https://github.com/org/repo/pull/9' WHERE id=?1",
                [&root.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET kind='revision',parent_task_id=?2,created_via='pr_review:review' WHERE id=?1",
                params![revision.id, root.id],
            )
            .unwrap();
            drop(conn);
            let fix = create_ready_chore_execution(&db, &revision.id);
            measured_run(&db, &fix, SOL_MODEL, 50, 20);
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET kind='revision_implementation' WHERE id=?1",
                [&fix.id],
            )
            .unwrap();
            drop(conn);
            let supervisor = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&root.id)
                        .kind(ExecutionKind::PrReview)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
            measured_run(&db, &supervisor, SOL_MODEL, 30, 30);
            let conn = db.connect().unwrap();
            conn.execute("INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at) VALUES ('sol-batch',?1,'base','{}','1','pre_merge',9,'https://github.com/org/repo/pull/9','collecting','head','1')", [&root.id]).unwrap();
            conn.execute("INSERT INTO pr_review_batch_members(id,batch_id,attempt,created_at,provider_effort,requested_driver,resolved_model,role,status,updated_at,execution_id) VALUES ('sol-member','sol-batch',1,'1','medium','codex',?2,'supervisor','pending','1',?1)", params![supervisor.id, SOL_MODEL]).unwrap();
            conn.execute("UPDATE work_executions SET driver=NULL WHERE id=?1", [&supervisor.id])
                .unwrap();
            drop(conn);
            let records = db.sol_comparison_records().unwrap();
            let runs = &records[0].runs;
            assert_eq!(runs.len(), 3);
            let fix = runs.iter().find(|r| r.execution_id == fix.id).unwrap();
            assert_eq!(fix.pipeline_stage.as_deref(), Some("review_finding_revision"));
            let supervisor = runs.iter().find(|r| r.execution_id == supervisor.id).unwrap();
            assert_eq!(supervisor.pipeline_stage.as_deref(), Some("review_supervisor"));
            assert_eq!(supervisor.driver.as_deref(), Some("codex"));
        }

        #[test]
        fn control_cohort_and_historical_or_unlaunched_executions_are_distinct() {
            let (_dir, db) = open_db();
            let product = create_product(&db);
            db.set_codex_sol_percentage(0).unwrap();
            for (index, eligible, launched) in [(0, true, true), (1, false, true), (2, true, false)] {
                let task = create_test_chore(&db, &product, format!("item {index}"));
                let execution = create_ready_chore_execution(&db, &task.id);
                db.select_codex_sol_model(&execution.id, eligible, ASTRA_MODEL).unwrap();
                if launched {
                    measured_run(&db, &execution, ASTRA_MODEL, 50, 10);
                }
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE tasks SET pr_url=?2 WHERE id=?1",
                        params![task.id, format!("https://github.com/org/repo/pull/{index}")],
                    )
                    .unwrap();
            }
            let records = db.sol_comparison_records().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].arm, "astra");
            assert_eq!(records[0].first_ci, None);
            assert!(!records[0].merged);
        }

        #[test]
        fn bounded_sol_query_returns_only_in_window_family_outcomes_without_loading_family_runs() {
            let (_dir, db) = open_db();
            let product = create_product(&db);
            db.set_codex_sol_percentage(100).unwrap();

            let early = create_test_chore(&db, &product, "early pr");
            let early_exec = create_ready_chore_execution(&db, &early.id);
            db.select_codex_sol_model(&early_exec.id, true, ASTRA_MODEL).unwrap();
            measured_run(&db, &early_exec, SOL_MODEL, 100, 100);

            let in_range = create_test_chore(&db, &product, "in range pr");
            let in_range_exec = create_ready_chore_execution(&db, &in_range.id);
            db.select_codex_sol_model(&in_range_exec.id, true, ASTRA_MODEL).unwrap();
            measured_run(&db, &in_range_exec, SOL_MODEL, 200, 500);

            let conn = db.connect().unwrap();
            for (id, pr_num, opened_at, merged_at) in [(&early.id, 1, "100", "150"), (&in_range.id, 2, "500", "560")] {
                conn.execute(
                    "UPDATE tasks SET pr_url=?2 WHERE id=?1",
                    params![id, format!("https://github.com/org/repo/pull/{pr_num}")],
                )
                .unwrap();
                conn.execute(
                    "UPDATE pr_family_outcomes SET opened_at=?2, first_driver='codex', merged_at=?3
                     WHERE work_item_id=?1",
                    params![id, opened_at, merged_at],
                )
                .unwrap();
            }
            drop(conn);

            let records = db.sol_comparison_records_in_window(Some(400), Some(600)).unwrap();
            assert_eq!(records.len(), 1);
            let family = records[0].family.as_ref().expect("in-window family outcome");
            assert_eq!(family.family_root, in_range.id);
            assert_eq!(family.first_driver.as_deref(), Some("codex"));
            assert!(
                family.runs.is_empty(),
                "Sol path skips loading merged-family runs from family_outcomes"
            );
            assert_eq!(records[0].runs.len(), 1);
            assert_eq!(records[0].runs[0].input_tokens, Some(200));
        }
    }
}

/// Runs created at or after `until_epoch_s` that belong to one of the given
/// executions or tasks (a task's runs include those of the review guides
/// generated for its PR). The restriction is in SQL (the id sets are the
/// ones the caller already resolved), so cost is bounded by those items' own
/// late runs, not by all history after `until`.
fn late_usage_runs(
    tx: &rusqlite::Transaction<'_>,
    until_epoch_s: i64,
    execution_ids: &[&str],
    work_item_ids: &[&str],
) -> Result<Vec<UsageRunRecord>> {
    let run_source = usage_run_source();
    let owned = execution_owned_by_any_sql("?3");
    let sql = format!(
        "SELECT {run_columns}
         FROM {run_source}
         WHERE CAST(wr.created_at AS INTEGER) >= ?1
           AND (wr.execution_id IN (SELECT value FROM json_each(?2))
                OR {owned})
         ORDER BY CAST(wr.created_at AS INTEGER) ASC, wr.id ASC",
        run_columns = *USAGE_RUN_COLUMNS
    );
    Ok(tx
        .prepare(&sql)?
        .query_map(
            params![
                until_epoch_s,
                query_ensure::id_array(execution_ids),
                query_ensure::id_array(work_item_ids)
            ],
            map_usage_run_record,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn usage_execution_error_sql() -> &'static str {
    "NULLIF(COALESCE(
        CASE WHEN we.status = 'cancelled' THEN NULLIF(TRIM(we.cancel_reason), '') END,
        NULLIF(TRIM(we.last_error), ''),
        (SELECT NULLIF(TRIM(r.error_text), '') FROM work_runs r
         WHERE r.execution_id = we.id AND NULLIF(TRIM(r.error_text), '') IS NOT NULL
         ORDER BY CAST(r.created_at AS INTEGER) DESC, r.id DESC LIMIT 1)
    ), '')"
}

/// Fetch intervals without a run-created-at predicate; these carry no countable usage.
fn fill_execution_peers(conn: &Connection, runs: &mut [UsageRunRecord]) -> Result<()> {
    let mut ids: Vec<&str> = runs.iter().map(|r| r.work_item_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut peers: HashMap<String, Vec<boss_usage_report::UsageExecutionInterval>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT we.work_item_id, we.id, CAST(we.started_at AS INTEGER),
                CASE WHEN we.status IN ('running', 'waiting_human') THEN CAST(we.finished_at AS INTEGER)
                     ELSE COALESCE(CAST(we.finished_at AS INTEGER),
                         (SELECT MAX(CAST(r.finished_at AS INTEGER)) FROM work_runs r WHERE r.execution_id = we.id)) END,
                we.kind, we.status
         FROM work_executions we
         WHERE we.work_item_id IN (SELECT value FROM json_each(?1)) AND we.started_at IS NOT NULL"
    )?;
    let rows = stmt.query_map([query_ensure::id_array(&ids)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            boss_usage_report::UsageExecutionInterval {
                execution_id: row.get(1)?,
                started_at_epoch_s: row.get(2)?,
                finished_at_epoch_s: row.get(3)?,
            },
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    for row in rows {
        let (item, interval, kind, status) = row?;
        if boss_usage_report::spend_class(&kind) != boss_protocol::SpendClass::Implementation {
            continue;
        }
        if interval.finished_at_epoch_s.is_none() && !matches!(status.as_str(), "running" | "waiting_human") {
            continue;
        }
        peers.entry(item).or_default().push(interval);
    }
    for run in runs {
        run.execution_peers = peers.get(&run.work_item_id).cloned().unwrap_or_default();
    }
    Ok(())
}

#[cfg(test)]
#[path = "cost_report_guide_tests.rs"]
mod guide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use boss_protocol::CreateRunInput;

    fn create_run(db: &WorkDb, execution_id: &str, status: &str) -> String {
        db.create_run(
            CreateRunInput::builder()
                .agent_id("worker-1")
                .execution_id(execution_id)
                .status(status)
                .build(),
        )
        .unwrap()
        .id
    }

    fn set_tokens(db: &WorkDb, run_id: &str, input_tokens: i64, output_tokens: i64) {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs
                 SET input_tokens = ?1, output_tokens = ?2, cache_creation_tokens = 0, cache_read_tokens = 0
                 WHERE id = ?3",
                params![input_tokens, output_tokens, run_id],
            )
            .unwrap();
    }

    fn projected_reason(run: &UsageRunRecord) -> String {
        boss_usage_report::classify_end_reason(boss_usage_report::EndReasonInput {
            execution_status: &run.execution_status,
            run_done_outcome: run.execution_run_done_outcome.as_deref(),
            error_text: run.execution_error_text.as_deref(),
            abandon_reason: run.execution_abandon_reason.as_deref(),
            execution_started: run.execution_started_at_epoch_s.is_some(),
            launch_failed: run.execution_launch_failed,
        })
        .value
        .to_owned()
    }

    #[test]
    fn cancellation_writers_preserve_provenance_without_failure_badges() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        for (reason, expected) in [
            (
                "start from the board refused: host ineligible",
                "cancelled:board_start_refused",
            ),
            (
                "pause-only forced dispatch refused: not paused",
                "cancelled:pause_refused",
            ),
            (
                "--host only applies to a queued execution",
                "cancelled:host_flag_not_queued",
            ),
            ("parked", "cancelled:parked"),
            ("parent PR merged", "cancelled:parent_pr_merged"),
            (
                "requested host dispatch failed during lease: timeout",
                "cancelled:requested_host_failed",
            ),
            ("explicit cancel", "cancelled:explicit"),
        ] {
            let chore = create_test_chore(&db, &product, reason);
            let execution = create_ready_chore_execution(&db, &chore.id);
            // A parked revision can retain its PR without ever starting a run;
            // series attributes that distinct PR by the execution's end reason.
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
                    [&execution.id],
                )
                .unwrap();
            let cancelled = db
                .cancel_execution_with(
                    &execution.id,
                    crate::CancelExecutionOpts {
                        reason: Some(reason.to_owned()),
                        queued_only: true,
                        record_failure_reason: false,
                    },
                )
                .unwrap();
            assert_eq!(cancelled.last_error, None);
            // No run exists: the series execution projection must still carry the reason.
            let records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
            let exec = records
                .finished_executions
                .iter()
                .find(|e| e.execution_id == execution.id)
                .unwrap();
            assert_eq!(exec.execution_error_text.as_deref(), Some(reason));
            let query = boss_usage_report::UsageSeriesQuery::builder()
                .since_epoch_s(0)
                .until_epoch_s(4_000_000_000)
                .generated_at_epoch_s(4_000_000_000)
                .capture_start_epoch_s(0)
                .completed_at_start_epoch_s(0)
                .retention_max_age_secs(86_400)
                .bucket(boss_protocol::UsageBucketWidth::Week)
                .group_by(boss_protocol::UsageDimension::EndReason)
                .build();
            let report = boss_usage_report::build_usage_series_report(&query, &records, None);
            assert!(
                report.groups.iter().any(|g| g == expected),
                "missing {expected}: {:?}",
                report.groups
            );
        }
        for (demote, expected) in [(false, "cancelled:task_changed"), (true, "cancelled:explicit_stop")] {
            let chore = create_test_chore(&db, &product, expected);
            let execution = create_ready_chore_execution(&db, &chore.id);
            db.start_execution_run(&execution.id, "agent", "repo", "lease", "ws", "/tmp/ws")
                .unwrap();
            if demote {
                assert!(db.cancel_running_execution_and_demote_task(&execution.id).unwrap().0);
            } else {
                assert!(db.cancel_running_execution(&execution.id).unwrap());
            }
            let records = db.usage_records_for_window(0, i64::MAX).unwrap();
            let run = records.runs.iter().find(|r| r.execution_id == execution.id).unwrap();
            assert_eq!(projected_reason(run), expected);
            assert_eq!(db.get_execution(&execution.id).unwrap().last_error, None);
        }
        let audit_cancel_rows: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM task_status_audit WHERE property = 'execution_cancelled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            audit_cancel_rows, 0,
            "cancel provenance must live on work_executions.cancel_reason, never task_status_audit"
        );
        // Error-free executions must project execution_error_text as None, not Some("").
        let clean_chore = create_test_chore(&db, &product, "error-free");
        let clean_exec = create_ready_chore_execution(&db, &clean_chore.id);
        db.start_execution_run(&clean_exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed', finished_at = '5000' WHERE id = ?1",
                [&clean_exec.id],
            )
            .unwrap();
        let row_records = db.usage_records_for_window(0, i64::MAX).unwrap();
        let clean_run = row_records
            .runs
            .iter()
            .find(|r| r.execution_id == clean_exec.id)
            .unwrap();
        assert_eq!(clean_run.execution_error_text, None);
        let series_records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
        let clean_series_exec = series_records
            .finished_executions
            .iter()
            .find(|e| e.execution_id == clean_exec.id)
            .unwrap();
        assert_eq!(clean_series_exec.execution_error_text, None);
    }

    #[test]
    fn engine_cancel_writers_project_distinct_end_reasons() {
        let (_dir, db) = open_db();
        let product = create_product(&db);

        // 1. Live execution cancelled when a dependency blocks its work item.
        let prereq = create_test_chore(&db, &product, "prerequisite");
        let dependent = create_test_chore(&db, &product, "dependent");
        let dep_exec = create_ready_chore_execution(&db, &dependent.id);
        db.start_execution_run(&dep_exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.add_dependency(boss_protocol::AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: prereq.id.clone(),
            relation: None,
        })
        .unwrap();
        let row_records = db.usage_records_for_window(0, i64::MAX).unwrap();
        let dep_run = row_records.runs.iter().find(|r| r.execution_id == dep_exec.id).unwrap();
        assert_eq!(projected_reason(dep_run), "cancelled:dependency_blocked");

        // 2. Never-started remediation execution bulk-cancelled on tombstone.
        let tomb_task = create_test_chore(&db, &product, "orphaned remediation");
        let tomb_exec = create_ready_chore_execution(&db, &tomb_task.id);
        db.test_tombstone_orphaned_remediation(&tomb_task.id).unwrap();
        let series_records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
        let tomb_series_exec = series_records
            .finished_executions
            .iter()
            .find(|e| e.execution_id == tomb_exec.id)
            .unwrap();
        assert_eq!(
            tomb_series_exec.execution_error_text.as_deref(),
            Some("remediation tombstoned")
        );
        let tomb_reason = boss_usage_report::classify_end_reason(
            boss_usage_report::EndReasonInput::builder()
                .execution_status(&tomb_series_exec.execution_status)
                .maybe_run_done_outcome(tomb_series_exec.execution_run_done_outcome.as_deref())
                .maybe_error_text(tomb_series_exec.execution_error_text.as_deref())
                .maybe_abandon_reason(tomb_series_exec.execution_abandon_reason.as_deref())
                .execution_started(tomb_series_exec.execution_started_at_epoch_s.is_some())
                .launch_failed(tomb_series_exec.execution_launch_failed)
                .build(),
        );
        assert_eq!(tomb_reason.value, "cancelled:remediation_tombstoned");

        // 3. Review-guide attempt execution cancelled by supersede re-request.
        let root = create_test_chore(&db, &product, "guide root");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
                [&root.id],
            )
            .unwrap();
        let (series_id, comparison_id) = crate::test_support::seed_review_guide_series(&db, &root.id);
        let first_attempt = db
            .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
            .unwrap();
        let guide_exec = db
            .create_pr_review_guide_execution(&comparison_id, "acme/widget")
            .unwrap();
        db.bind_pr_review_guide_attempt_execution(&first_attempt.id, &guide_exec.id)
            .unwrap();
        db.retry_pr_review_guide(&root.id, None, "review-guide-v1").unwrap();
        let series_records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
        let guide_series_exec = series_records
            .finished_executions
            .iter()
            .find(|e| e.execution_id == guide_exec.id)
            .unwrap();
        assert_eq!(
            guide_series_exec.execution_error_text.as_deref(),
            Some("review guide superseded")
        );
        let guide_reason = boss_usage_report::classify_end_reason(
            boss_usage_report::EndReasonInput::builder()
                .execution_status(&guide_series_exec.execution_status)
                .maybe_run_done_outcome(guide_series_exec.execution_run_done_outcome.as_deref())
                .maybe_error_text(guide_series_exec.execution_error_text.as_deref())
                .maybe_abandon_reason(guide_series_exec.execution_abandon_reason.as_deref())
                .execution_started(guide_series_exec.execution_started_at_epoch_s.is_some())
                .launch_failed(guide_series_exec.execution_launch_failed)
                .build(),
        );
        assert_eq!(guide_reason.value, "cancelled:review_guide_superseded");
    }

    #[test]
    fn fatal_driver_writer_projects_driver_error_end_reason() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let chore = create_test_chore(&db, &product, "fatal driver");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.fail_pane_parked_execution(
            &execution.id,
            "driver reported terminal error: Fatal error: {\"type\":\"error\",\"status\":400}",
        )
        .unwrap();
        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(projected_reason(&records.runs[0]), "failed:driver_error");
    }

    #[test]
    fn all_runs_share_latest_execution_error_and_legacy_launch_failure() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let chore = create_test_chore(&db, &product, "two runs");
        let execution = create_ready_chore_execution(&db, &chore.id);
        let first = create_run(&db, &execution.id, "failed");
        let second = create_run(&db, &execution.id, "failed");
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_runs SET created_at = '1000', error_text = 'progression-run-timeout: old' WHERE id = ?1",
            [&first],
        )
        .unwrap();
        conn.execute("UPDATE work_runs SET created_at = '1500', error_text = 'driver reported terminal error: fatal' WHERE id = ?1", [&second]).unwrap();
        conn.execute("UPDATE work_executions SET status = 'failed', started_at = '900', finished_at = '1800', last_error = NULL WHERE id = ?1", [&execution.id]).unwrap();
        drop(conn);
        let records = db.usage_records_for_window(0, 2000).unwrap();
        assert_eq!(records.runs.len(), 2);
        for run in &records.runs {
            assert_eq!(projected_reason(run), "failed:driver_error");
        }
        let series = db.usage_series_records_for_window(0, 2000).unwrap();
        assert_eq!(
            series.finished_executions[0].execution_error_text,
            records.runs[0].execution_error_text
        );
        let conn = db.connect().unwrap();
        conn.execute("UPDATE work_runs SET error_text = ' ' WHERE id = ?1", [&second])
            .unwrap();
        conn.execute(
            "UPDATE work_executions SET pre_start_failure_count = 1, launch_failed = 0 WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
        drop(conn);
        let records = db.usage_records_for_window(0, 2000).unwrap();
        for run in &records.runs {
            assert!(run.execution_launch_failed);
            assert_eq!(
                run.execution_error_text.as_deref(),
                Some("progression-run-timeout: old")
            );
        }
    }

    #[test]
    fn pre_window_live_peer_is_reported_without_counting_its_tokens() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "item", &product, "chore", None);
        for (id, created) in [("old", 500), ("new", 1500), ("legacy", 400), ("legacy_closed_run", 300)] {
            insert_run(&conn, &format!("run_{id}"), id, "item", "chore_implementation", created);
            conn.execute("UPDATE work_executions SET started_at = created_at WHERE id = ?1", [id])
                .unwrap();
        }
        conn.execute("UPDATE work_executions SET status = 'running' WHERE id = 'old'", [])
            .unwrap();
        conn.execute("UPDATE work_executions SET finished_at = '1800' WHERE id = 'new'", [])
            .unwrap();
        conn.execute(
            "UPDATE work_runs SET finished_at = '600' WHERE execution_id = 'legacy_closed_run'",
            [],
        )
        .unwrap();
        drop(conn);
        let records = db.usage_records_for_window(1000, 2000).unwrap();
        assert_eq!(records.runs.len(), 1);
        let query = boss_usage_report::UsageRowsQuery::builder()
            .since_epoch_s(1000)
            .until_epoch_s(2000)
            .generated_at_epoch_s(2000)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(86_400)
            .build();
        let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
        assert_eq!(report.overall.runs_total, 1);
        let run = &report.tasks[0].executions[0].runs[0];
        let overlap = run
            .caveats
            .iter()
            .find(|c| c.code == boss_usage_report::caveat::OVERLAPPING_EXECUTION)
            .unwrap();
        assert_eq!(overlap.detail.as_deref(), Some("old"));
        let series = db.usage_series_records_for_window(1000, 2000).unwrap();
        let query = boss_usage_report::UsageSeriesQuery::builder()
            .since_epoch_s(1000)
            .until_epoch_s(2000)
            .generated_at_epoch_s(2000)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(86_400)
            .bucket(boss_protocol::UsageBucketWidth::Hour)
            .build();
        let report = boss_usage_report::build_usage_series_report(&query, &series, None);
        assert_eq!(
            report
                .buckets
                .iter()
                .flat_map(|b| &b.cells)
                .map(|c| c.measurement.runs_total)
                .sum::<u32>(),
            1
        );
        assert!(
            report
                .coverage
                .by_caveat
                .iter()
                .any(|c| c.code == boss_usage_report::caveat::OVERLAPPING_EXECUTION && c.runs == 1)
        );
    }

    #[test]
    fn cost_records_for_work_item_joins_task_and_execution_context() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let task = create_test_chore(&db, &product_id, "Fix cursor flicker");
        let execution = create_ready_chore_execution(&db, &task.id);

        let measured_run = create_run(&db, &execution.id, "completed");
        set_tokens(&db, &measured_run, 100, 50);
        // No tokens set — stays NULL, exercising the unmeasured path.
        create_run(&db, &execution.id, "orphaned");

        let records = db.cost_records_for_work_item(&task.id).expect("query succeeds");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].work_item_name.as_deref(), Some("Fix cursor flicker"));
        assert_eq!(records[0].execution_kind, "chore_implementation");
        assert_eq!(records[0].input_tokens, Some(100));
        assert_eq!(records[1].input_tokens, None);
    }

    #[test]
    fn cost_records_for_window_filters_by_created_at() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let task = create_test_chore(&db, &product_id, "Fix cursor flicker");
        let execution = create_ready_chore_execution(&db, &task.id);
        let run_id = create_run(&db, &execution.id, "completed");
        set_tokens(&db, &run_id, 10, 0);

        let created_at: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT CAST(created_at AS INTEGER) FROM work_runs WHERE id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .unwrap();

        let inside = db
            .cost_records_for_window(created_at, created_at + 1)
            .expect("query succeeds");
        assert_eq!(inside.len(), 1);

        let outside = db
            .cost_records_for_window(created_at + 1, created_at + 100)
            .expect("query succeeds");
        assert!(outside.is_empty());
    }
    // ── usage rows projection ─────────────────────────────────────────────

    fn insert_task(conn: &Connection, id: &str, product_id: &str, kind: &str, parent: Option<&str>) {
        conn.execute(
            "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, parent_task_id)
             VALUES (?1, ?2, ?3, ?1, 'done', '1', '1', ?4)",
            params![id, product_id, kind, parent],
        )
        .unwrap();
    }

    fn insert_run(conn: &Connection, run_id: &str, execution_id: &str, work_item_id: &str, kind: &str, created: i64) {
        insert_run_with_driver(conn, run_id, execution_id, work_item_id, kind, created, Some("claude"));
    }

    fn insert_run_with_driver(
        conn: &Connection,
        run_id: &str,
        execution_id: &str,
        work_item_id: &str,
        kind: &str,
        created: i64,
        driver: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver)
             VALUES (?1, ?2, ?3, 'completed', 'https://example.test/repo', ?4, ?5)",
            params![execution_id, work_item_id, kind, created.to_string(), driver],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens)
             VALUES (?1, ?2, 'worker', 'completed', ?3, 5, 7)",
            params![run_id, execution_id, created.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn cost_records_with_revisions_fold_in_every_revision_of_the_chain_and_nothing_else() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "root", &product_id, "chore", None);
        insert_task(&conn, "rev_a", &product_id, "revision", Some("root"));
        // Legacy nesting: a revision parented to a revision is still in the chain.
        insert_task(&conn, "rev_b", &product_id, "revision", Some("rev_a"));
        insert_task(&conn, "other", &product_id, "chore", None);
        insert_run(&conn, "run_root", "exec_root", "root", "chore_implementation", 100);
        insert_run(
            &conn,
            "run_rev_a",
            "exec_rev_a",
            "rev_a",
            "revision_implementation",
            200,
        );
        insert_run(
            &conn,
            "run_rev_b",
            "exec_rev_b",
            "rev_b",
            "revision_implementation",
            300,
        );
        insert_run(&conn, "run_other", "exec_other", "other", "chore_implementation", 400);
        drop(conn);

        let (records, revisions) = db.cost_records_for_work_item_with_revisions("root").unwrap();
        let run_ids: Vec<&str> = records.iter().map(|record| record.run_id.as_str()).collect();
        assert_eq!(run_ids, ["run_root", "run_rev_a", "run_rev_b"]);
        assert_eq!(revisions, 2);

        let direct = db.cost_records_for_work_item("root").unwrap();
        assert_eq!(direct.len(), 1, "the direct fetch is unchanged");

        let (leaf, leaf_revisions) = db.cost_records_for_work_item_with_revisions("rev_b").unwrap();
        assert_eq!(leaf.len(), 1, "a revision's own cost does not pull in its parent");
        assert_eq!(leaf_revisions, 0);
    }

    #[test]
    fn cost_records_with_revisions_count_tombstoned_revisions_and_descendants() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "root", &product_id, "chore", None);
        insert_task(&conn, "rev_tombstoned", &product_id, "revision", Some("root"));
        insert_task(&conn, "rev_nested", &product_id, "revision", Some("rev_tombstoned"));
        conn.execute("UPDATE tasks SET deleted_at = '9' WHERE id = 'rev_tombstoned'", [])
            .unwrap();
        insert_run(&conn, "run_root", "exec_root", "root", "chore_implementation", 100);
        insert_run(
            &conn,
            "run_tombstoned",
            "exec_tombstoned",
            "rev_tombstoned",
            "revision_implementation",
            200,
        );
        insert_run(
            &conn,
            "run_nested",
            "exec_nested",
            "rev_nested",
            "revision_implementation",
            300,
        );
        drop(conn);

        let (records, revisions) = db.cost_records_for_work_item_with_revisions("root").unwrap();
        let run_ids: Vec<&str> = records.iter().map(|record| record.run_id.as_str()).collect();
        assert_eq!(run_ids, ["run_root", "run_tombstoned", "run_nested"]);
        assert_eq!(revisions, 2);
    }

    #[test]
    fn usage_records_keep_taskless_executions_and_carry_every_chain_root() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "root", &product_id, "chore", None);
        insert_task(&conn, "rev_a", &product_id, "revision", Some("root"));
        // Legacy nesting: a revision parented to a revision still resolves to the root.
        insert_task(&conn, "rev_b", &product_id, "revision", Some("rev_a"));
        insert_run(
            &conn,
            "run_root_old",
            "exec_root_old",
            "root",
            "chore_implementation",
            100,
        );
        insert_run(
            &conn,
            "run_rev_b",
            "exec_rev_b",
            "rev_b",
            "revision_implementation",
            2_000,
        );
        insert_run(
            &conn,
            "run_guide",
            "exec_guide",
            "comparison_1",
            "pr_review_guide",
            2_001,
        );
        drop(conn);

        let records = db.usage_records_for_window(1_000, 3_000).unwrap();
        let run_ids: Vec<&str> = records.runs.iter().map(|run| run.run_id.as_str()).collect();
        assert_eq!(run_ids, ["run_rev_b", "run_guide"], "the old run is outside the window");

        let guide = records.runs.iter().find(|run| run.run_id == "run_guide").unwrap();
        assert_eq!(guide.work_item_id, "comparison_1");
        assert_eq!(guide.driver, RecordedDriver::LaunchTuple("claude".into()));
        assert_eq!(guide.input_tokens, Some(5));
        assert_eq!(guide.cache_creation_tokens, None, "an unset class stays NULL");

        let task_ids: Vec<&str> = records.tasks.iter().map(|task| task.task_id.as_str()).collect();
        assert_eq!(
            task_ids,
            ["rev_b", "root"],
            "the revision's task and its chain root, and nothing for the taskless execution"
        );
        let rev = records.tasks.iter().find(|task| task.task_id == "rev_b").unwrap();
        assert_eq!(rev.chain_root_id, "root");
        let root = records.tasks.iter().find(|task| task.task_id == "root").unwrap();
        assert_eq!(root.chain_root_id, "root");
        assert_eq!(
            root.run_count_all_time, 1,
            "the root's run is outside the window but counted"
        );
        assert_eq!(rev.run_count_all_time, 1);
    }

    #[test]
    fn a_launch_tuple_driver_wins_over_the_current_task_pin() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "t", &product_id, "chore", None);
        conn.execute("UPDATE tasks SET driver = 'codex' WHERE id = 't'", [])
            .unwrap();
        insert_run_with_driver(
            &conn,
            "run_launch",
            "exec_launch",
            "t",
            "chore_implementation",
            1_500,
            Some("claude"),
        );
        drop(conn);

        let records = db.usage_records_for_window(1_000, 2_000).unwrap();
        assert_eq!(records.runs.len(), 1);
        assert_eq!(records.runs[0].driver, RecordedDriver::LaunchTuple("claude".into()));
    }

    #[test]
    fn a_null_launch_tuple_resolves_from_the_task_pin() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "t", &product_id, "chore", None);
        conn.execute("UPDATE tasks SET driver = 'codex' WHERE id = 't'", [])
            .unwrap();
        insert_run_with_driver(
            &conn,
            "run_resolved",
            "exec_resolved",
            "t",
            "chore_implementation",
            1_500,
            None,
        );
        conn.execute(
            "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens)
             VALUES ('run_resolved_2', 'exec_resolved', 'worker', 'completed', '1600', 5, 7)",
            [],
        )
        .unwrap();
        drop(conn);

        let records = db.usage_records_for_window(1_000, 2_000).unwrap();
        assert_eq!(records.runs.len(), 2);
        for run in &records.runs {
            assert_eq!(run.driver, RecordedDriver::Resolved("codex".into()));
        }
    }

    #[test]
    fn null_launch_tuples_resolve_in_one_batch_across_distinct_pins() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "t_codex", &product_id, "chore", None);
        insert_task(&conn, "t_claude", &product_id, "chore", None);
        insert_task(&conn, "t_default", &product_id, "chore", None);
        conn.execute("UPDATE tasks SET driver = 'codex' WHERE id = 't_codex'", [])
            .unwrap();
        conn.execute("UPDATE tasks SET driver = 'claude' WHERE id = 't_claude'", [])
            .unwrap();
        insert_run_with_driver(
            &conn,
            "run_codex",
            "exec_codex",
            "t_codex",
            "chore_implementation",
            1_500,
            None,
        );
        insert_run_with_driver(
            &conn,
            "run_claude",
            "exec_claude",
            "t_claude",
            "chore_implementation",
            1_510,
            None,
        );
        insert_run_with_driver(
            &conn,
            "run_default",
            "exec_default",
            "t_default",
            "chore_implementation",
            1_520,
            None,
        );
        drop(conn);

        let records = db.usage_records_for_window(1_000, 2_000).unwrap();
        assert_eq!(records.runs.len(), 3);
        let driver_of = |id: &str| {
            records
                .runs
                .iter()
                .find(|run| run.run_id == id)
                .map(|run| run.driver.clone())
                .unwrap()
        };
        assert_eq!(driver_of("run_codex"), RecordedDriver::Resolved("codex".into()));
        assert_eq!(driver_of("run_claude"), RecordedDriver::Resolved("claude".into()));
        assert_eq!(
            driver_of("run_default"),
            RecordedDriver::Resolved(boss_engine_effort::ENGINE_DEFAULT_DRIVER.into())
        );
    }

    #[test]
    fn a_null_launch_tuple_that_cannot_resolve_stays_unknown() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_run_with_driver(
            &conn,
            "run_unknown",
            "exec_unknown",
            "not_a_task",
            "progression",
            1_500,
            None,
        );
        drop(conn);

        let records = db.usage_records_for_window(1_000, 2_000).unwrap();
        assert_eq!(records.runs.len(), 1);
        assert_eq!(records.runs[0].driver, RecordedDriver::Unknown);
    }

    #[test]
    fn an_unrecognised_execution_kind_with_null_driver_does_not_fail_the_window() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "t", &product_id, "chore", None);
        insert_run_with_driver(
            &conn,
            "run_task_unknown_kind",
            "exec_task_unknown_kind",
            "t",
            "kind_from_another_build",
            1_500,
            None,
        );
        insert_run_with_driver(
            &conn,
            "run_taskless_unknown_kind",
            "exec_taskless_unknown_kind",
            "not_a_task",
            "kind_from_another_build",
            1_501,
            None,
        );
        drop(conn);

        let records = db.usage_records_for_window(1_000, 2_000).unwrap();
        assert_eq!(records.runs.len(), 2);
        for run in &records.runs {
            assert_eq!(run.driver, RecordedDriver::Unknown);
        }
    }

    #[test]
    fn usage_window_is_half_open_on_run_creation() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "t", &product_id, "chore", None);
        insert_run(&conn, "at_since", "e1", "t", "chore_implementation", 1_000);
        insert_run(&conn, "at_until", "e2", "t", "chore_implementation", 2_000);
        drop(conn);
        let records = db.usage_records_for_window(1_000, 2_000).unwrap();
        assert_eq!(records.runs.len(), 1);
        assert_eq!(records.runs[0].run_id, "at_since");
    }

    #[test]
    fn the_window_predicate_seeks_the_created_at_index() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        let run_source = usage_run_source();
        let plan: String = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT {run_columns}
                 FROM {run_source}
                 WHERE CAST(wr.created_at AS INTEGER) >= 1 AND CAST(wr.created_at AS INTEGER) < 2",
                run_columns = *USAGE_RUN_COLUMNS
            ))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(
            plan.contains("work_runs_created_at_epoch_idx"),
            "the window read must use the expression index, plan was:\n{plan}"
        );
    }

    #[test]
    fn a_database_without_the_created_at_index_gains_it_on_open() {
        let (dir, db) = open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(&format!(
                "DROP INDEX work_runs_created_at_epoch_idx;
                 DELETE FROM schema_migrations WHERE id = '{USAGE_WINDOW_INDEX_MIGRATION_ID}';"
            ))
            .unwrap();
        }
        drop(db);
        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'work_runs_created_at_epoch_idx')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(present, "opening an older database must add the index");
        drop(dir);
    }

    /// The seed fixture is the only way an isolated engine gets usage to show,
    /// so it must keep applying to the current schema and keep covering every
    /// case the usage rows request has to render.
    #[test]
    fn the_seed_fixture_applies_and_covers_every_driver_and_coverage_state() {
        use boss_protocol::{RunCoverage, UsageDimension};
        use boss_usage_report::{UsageRowsQuery, build_usage_rows_report, caveat};

        let (_dir, db) = open_db();
        db.connect()
            .unwrap()
            .execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL")))
            .expect("the seed fixture applies to a freshly migrated database");
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let records = db.usage_records_for_window(0, now + 86_400).unwrap();
        assert_eq!(records.runs.len(), 33);

        let query = |since: i64| {
            UsageRowsQuery::builder()
                .since_epoch_s(since)
                .until_epoch_s(now + 86_400)
                .generated_at_epoch_s(now)
                .capture_start_epoch_s(1_785_144_180)
                .retention_max_age_secs(14 * 86_400)
                .build()
        };
        let priced = |model: &str, _tokens: boss_usage_report::PricedTokens| {
            (model.contains("claude") || model.contains("grok-4.6") || model.contains("gemini-4-neon")).then_some(1.0)
        };
        let report = build_usage_rows_report(&query(0), &records, Some(&priced));

        let experiment = report
            .observed_experiments
            .iter()
            .find(|e| e.experiment == "batched_search")
            .unwrap();
        let treatment = experiment.arms.iter().find(|a| a.arm == "treatment").unwrap();
        assert_eq!((treatment.runs, treatment.families), (4, 2));
        let stages = report
            .dimension_values
            .iter()
            .find(|d| d.dimension == UsageDimension::PipelineStage)
            .unwrap();
        for stage in [
            "filed_work",
            "review_finding_revision",
            "ci_fix_revision",
            "conflict_revision",
            "progression_minted_work",
            "post_merge_follow_up",
            "review_supervisor",
            "review_guide",
            "pre_merge_review",
            "post_merge_review",
            "project_design",
            "progression",
            "product_design",
            "automation_triage",
            "answer_agent",
            "unclassified",
        ] {
            assert!(stages.values.iter().any(|v| v.value == stage), "missing {stage}");
        }
        let series_records = db.usage_series_records_for_window(0, now + 86_400).unwrap();
        let supervisor = series_records
            .finished_executions
            .iter()
            .find(|e| e.execution_id == "exec_seed_a2")
            .unwrap();
        assert_eq!(supervisor.review_member_role.as_deref(), Some("supervisor"));
        assert_eq!(
            supervisor.experiment_arms.as_deref(),
            Some(r#"{"batched_search":"control"}"#)
        );

        let coverage = &report.coverage;
        assert_eq!(
            (
                coverage.runs_total,
                coverage.runs_complete,
                coverage.runs_partial,
                coverage.runs_zero,
                coverage.runs_unmeasured,
                coverage.runs_excluded_credit_billed
            ),
            (32, 25, 2, 1, 4, 1)
        );
        let end_reasons = report
            .dimension_values
            .iter()
            .find(|d| d.dimension == UsageDimension::EndReason)
            .unwrap();
        for expected in [
            "completed:delivered",
            "completed:no_changes_needed",
            "completed:undeclared",
            "failed:declared_blocked",
            "failed:pre_start",
            "orphaned:stale_worker_reconcile",
            "cancelled:parent_pr_merged",
            "abandoned:redundant_duplicate",
        ] {
            assert!(
                end_reasons.values.iter().any(|v| v.value == expected),
                "missing end_reason {expected} in {:?}",
                end_reasons.values
            );
        }
        assert_eq!(
            report.taskless.len(),
            6,
            "answer agent, automation triage, unresolvable progression, and 3 coordinator sessions"
        );
        // The review guide is listed under the task that owns its PR.
        let guide_owner = report
            .tasks
            .iter()
            .find(|t| t.task_id == "task_seed_a_claude")
            .expect("the guide's owning task is in the report");
        let guide = guide_owner
            .executions
            .iter()
            .find(|e| e.kind == "pr_review_guide")
            .expect("the review guide execution is listed under its owning task");
        assert_eq!(guide.work_item_id, "comparison_seed_1");
        assert_eq!(
            (guide.measurement.runs_measured, guide.measurement.input_tokens),
            (1, Some(10_000)),
            "the Codex guide run's 30,000 cached tokens are taken out of its input"
        );
        let coord = report
            .coordinator_measurement
            .as_ref()
            .expect("seed fixture must include coordinator usage");
        assert_eq!(coord.runs_total, 4);
        assert_eq!(coord.runs_measured, 3);
        assert_eq!(coord.runs_unmeasured, 1);
        let drivers = report
            .dimension_values
            .iter()
            .find(|d| d.dimension == UsageDimension::Driver)
            .unwrap();
        let driver_values: Vec<&str> = drivers.values.iter().map(|v| v.value.as_str()).collect();
        for expected in ["claude", "codex", "grok", "agy", "kiro", "(none)"] {
            assert!(
                driver_values.contains(&expected),
                "{expected} missing from {driver_values:?}"
            );
        }
        let kinds = report
            .dimension_values
            .iter()
            .find(|d| d.dimension == UsageDimension::ExecutionKind)
            .unwrap();
        assert!(
            kinds
                .values
                .iter()
                .any(|v| v.value == boss_protocol::COORDINATOR_USAGE_KIND && v.label == "Coordinator" && v.runs == 4),
            "execution_kind dimension must expose Coordinator: {:?}",
            kinds.values
        );
        let count = |code: &str| coverage.by_caveat.iter().find(|c| c.code == code).map_or(0, |c| c.runs);
        for code in [
            caveat::PRE_CAPTURE,
            caveat::DRIVER_NOT_RECORDED,
            caveat::SUBAGENTS_EXCLUDED,
            caveat::SYNTHETIC_MODEL,
            caveat::MODEL_FROM_LAUNCH_TUPLE,
            caveat::TOKENS_PARTIAL,
            caveat::USAGE_UNAVAILABLE,
            caveat::OVERLAPPING_EXECUTION,
        ] {
            assert!(count(code) > 0, "the seed has no run with caveat {code}");
        }
        assert_eq!(count(caveat::OVERLAPPING_EXECUTION), 2);
        assert!(report.spans_capture_boundary);
        assert!(report.overall.runs_unmeasured == 4 && report.overall.runs_zero == 1);
        assert_eq!(report.overall.runs_excluded_credit_billed, 1);
        assert_eq!(report.overall.runs_total, 33);
        assert_eq!(report.overall.provider_credits.len(), 1);
        assert_eq!(report.overall.provider_credits[0].unit, "kiro_credit");

        // Grok and Antigravity: cache writes stay NULL in stored tokens and
        // still price as an API-equivalent subscription estimate.
        let all_runs: Vec<_> = report
            .tasks
            .iter()
            .flat_map(|t| std::iter::once(t).chain(t.revisions.iter()))
            .flat_map(|t| t.executions.iter())
            .flat_map(|e| e.runs.iter().map(move |r| (e.driver.as_deref(), r)))
            .collect();
        for driver in ["grok", "agy"] {
            let (_, run) = all_runs
                .iter()
                .find(|(d, r)| *d == Some(driver) && r.coverage == RunCoverage::Partial)
                .unwrap_or_else(|| panic!("a partial {driver} run"));
            assert_eq!(run.tokens.as_ref().unwrap().cache_creation, None);
            assert_eq!(run.agent_active_ms, None);
            assert_eq!(run.unpriceable_cause, None);
            assert_eq!(run.estimated_usd, Some(1.0));
            assert!(
                run.caveats
                    .iter()
                    .any(|c| c.detail.as_deref() == Some("API-equivalent estimate (subscription driver)")),
                "{driver} missing subscription_estimate"
            );
        }

        // The context shape: Claude and Codex record all four figures, Grok
        // and Antigravity only the first and peak prompt, and the runs that
        // made no model call or were never captured record none.
        let calls = &report.overall_calls;
        assert_eq!((calls.runs_with_rounds, calls.rounds), (28, 447));
        // Coordinator hourly/model slices contribute their recorded rounds,
        // but do not invent worker-run first-call or compaction observations.
        let coordinator_rounds: i64 = report
            .taskless
            .iter()
            .filter(|execution| execution.kind == "coordinator")
            .map(|execution| execution.calls.rounds)
            .sum();
        assert_eq!(coordinator_rounds, 99);
        assert_eq!(calls.rounds - coordinator_rounds, 348);
        assert_eq!(calls.runs_with_first_call_context, 23);
        assert_eq!(calls.runs_with_peak_context, 23);
        assert_eq!(calls.max_peak_context, Some(205_000));
        assert_eq!(
            (calls.runs_with_compactions_recorded, calls.runs_compacted),
            (21, 4),
            "Grok and Antigravity record no compactions; they are not 21 + 2 runs that did not compact"
        );

        // End-reason dimension: the seed covers completed, failed, orphaned,
        // cancelled, and abandoned end reasons from done declarations, engine
        // error text, and abandonment audit rows.
        let mut by_end_reason = query(0);
        by_end_reason.group_by = vec![boss_protocol::UsageDimension::EndReason];
        let end_reason_report = build_usage_rows_report(&by_end_reason, &records, None);
        let end_reason_keys: std::collections::BTreeSet<&str> = end_reason_report
            .groups
            .iter()
            .map(|g| g.key[0].value.as_str())
            .collect();
        for expected in [
            boss_usage_report::end_reason_code::COMPLETED_DELIVERED,
            boss_usage_report::end_reason_code::COMPLETED_NO_CHANGES_NEEDED,
            boss_usage_report::end_reason_code::FAILED_DECLARED_BLOCKED,
            boss_usage_report::end_reason_code::FAILED_PRE_START,
            boss_usage_report::end_reason_code::ORPHANED_STALE_WORKER_RECONCILE,
            boss_usage_report::end_reason_code::CANCELLED_PARENT_PR_MERGED,
            boss_usage_report::end_reason_code::ABANDONED_REDUNDANT_DUPLICATE,
        ] {
            assert!(
                end_reason_keys.contains(expected),
                "the seed is missing end_reason group {expected} (found {end_reason_keys:?})"
            );
        }
        for driver in ["grok", "agy"] {
            let (_, run) = all_runs
                .iter()
                .find(|(d, _)| *d == Some(driver))
                .unwrap_or_else(|| panic!("a {driver} run"));
            assert!(run.first_call_context_tokens.is_some() && run.peak_context_tokens.is_some());
            assert_eq!((run.first_call_cache_write_tokens, run.compactions), (None, None));
            assert_eq!(
                run.tool_calls, None,
                "{driver} runs must keep tool_calls NULL in the seed fixture"
            );
        }

        // Tool-call classes: 17 Claude and Codex worker runs record them;
        // Grok, Antigravity, pre-capture, zero, synthetic, unmeasured, and
        // coordinator rows stay NULL.
        let tools = &report.overall_tool_calls;
        assert_eq!(tools.runs_with_tool_calls, 17);
        assert!(tools.shell_classes_approximate);
        assert_eq!(tools.poll.calls, 11);
        assert_eq!(tools.wait.calls, 4);
        assert_eq!(tools.ci_watch.calls, 2);
        assert_eq!(
            (tools.runs_with_poll_yield, tools.poll_requested_yield_ms),
            (3, 330_000)
        );
        assert_eq!((tools.runs_with_poll_wall_gap, tools.poll_wall_gap_ms), (3, 130_900));
        for coord_exec in report
            .taskless
            .iter()
            .filter(|execution| execution.kind == boss_protocol::COORDINATOR_USAGE_KIND)
        {
            assert_eq!(coord_exec.tool_calls.runs_with_tool_calls, 0);
        }

        // A recent window: the chain root whose own run is 40 days old is
        // still emitted to hold its recent revision.
        let recent = build_usage_rows_report(&query(now - 7 * 86_400), &records, None);
        let ghost = recent
            .tasks
            .iter()
            .find(|t| t.task_id == "task_seed_c_ghost_root")
            .unwrap();
        assert_eq!(ghost.direct.runs_total, 0);
        assert_eq!(ghost.runs_outside_window, 1);
        assert_eq!(ghost.revisions.len(), 1);
        assert!(ghost.inclusive.as_ref().unwrap().total_tokens > 0);
    }

    #[test]
    fn usage_series_records_include_chain_member_runs_after_until_for_members_created_in_window() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = create_test_chore(&db, &product_id, "created in window");
        let execution = create_ready_chore_execution(&db, &chore.id);
        let in_window = create_run(&db, &execution.id, "completed");
        let late = create_run(&db, &execution.id, "completed");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET created_at = '1500', completed_at = '1800' WHERE id = ?1",
                params![chore.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET created_at = '1500', finished_at = '1800' WHERE id = ?1",
                params![execution.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_runs SET created_at = '1600' WHERE id = ?1",
                params![in_window],
            )
            .unwrap();
            conn.execute("UPDATE work_runs SET created_at = '3000' WHERE id = ?1", params![late])
                .unwrap();
        }
        let records = db.usage_series_records_for_window(1_000, 2_000).unwrap();
        assert!(records.runs.iter().any(|r| r.run_id == in_window));
        assert_eq!(
            records.runs.iter().filter(|r| r.run_id == late).count(),
            1,
            "a run after `until` of a chain member created inside the window is counted once"
        );
    }

    #[test]
    fn usage_series_completion_cost_includes_member_run_after_until_independent_of_since() {
        use boss_protocol::UsageBucketWidth;
        use boss_usage_report::{UsageSeriesQuery, build_usage_series_report};

        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "root", &product_id, "chore", None);
        conn.execute(
            "UPDATE tasks SET created_at = '1500', completed_at = '1800' WHERE id = 'root'",
            [],
        )
        .unwrap();
        // In-window execution (finished inside the window): 5 in / 7 out.
        insert_run(&conn, "r_in", "e_in", "root", "chore_implementation", 1_600);
        conn.execute("UPDATE work_executions SET finished_at = '1800' WHERE id = 'e_in'", [])
            .unwrap();
        // Post-merge execution created after `until` and still unfinished, so it
        // cannot enter the finished-executions fetch: only the chain-member
        // fetch can supply it. 5 in / 7 out.
        insert_run(&conn, "r_late", "e_late", "root", "chore_implementation", 3_100);
        drop(conn);

        let build = |since: i64| {
            let records = db.usage_series_records_for_window(since, 2_000).unwrap();
            let q = UsageSeriesQuery::builder()
                .since_epoch_s(since)
                .until_epoch_s(2_000)
                .generated_at_epoch_s(10_000)
                .capture_start_epoch_s(0)
                .completed_at_start_epoch_s(0)
                .retention_max_age_secs(14 * 86_400)
                .bucket(UsageBucketWidth::Week)
                .build();
            let report = build_usage_series_report(&q, &records, None);
            let sum = |f: &dyn Fn(&boss_protocol::CostMeasurement) -> Option<i64>| -> (i64, i64) {
                let cells = report.buckets.iter().flat_map(|b| b.cells.iter());
                let own: i64 = cells.clone().filter_map(|c| f(&c.measurement)).sum();
                let completed: i64 = cells.filter_map(|c| f(&c.tasks_completed_cost)).sum();
                (own, completed)
            };
            (sum(&|m| m.input_tokens), sum(&|m| m.output_tokens))
        };
        // The window's own measurement excludes the post-`until` run; the
        // completed root's attributed cost includes it exactly once.
        assert_eq!(build(1_000), ((5, 10), (7, 14)));
        // Widening `since` must not change the completion bucket's cost.
        assert_eq!(build(0), ((5, 10), (7, 14)));
    }

    #[test]
    fn usage_series_records_pull_out_of_window_chain_runs_for_tasks_completed_in_window() {
        use boss_protocol::UsageBucketWidth;
        use boss_usage_report::{UsageSeriesQuery, build_usage_series_report, note};

        let (_dir, db) = open_db();
        db.connect()
            .unwrap()
            .execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL")))
            .expect("the seed fixture applies to a freshly migrated database");
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // 7-day window: task_seed_c_ghost_root completed 10h ago, while its own
        // run (`run_seed_c0_1`) was 40 days ago (outside the 7d window!).
        let since = now - 7 * 86_400;
        let until = now + 86_400;
        let records = db.usage_series_records_for_window(since, until).unwrap();
        assert!(
            records.runs.iter().any(|r| r.run_id == "run_seed_c0_1"),
            "out-of-window root run must be pulled for attributed task cost"
        );
        let q = UsageSeriesQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(until)
            .generated_at_epoch_s(now)
            .capture_start_epoch_s(1_785_144_180)
            .completed_at_start_epoch_s(1_782_805_232)
            .retention_max_age_secs(14 * 86_400)
            .bucket(UsageBucketWidth::Week)
            .build();
        let report = build_usage_series_report(&q, &records, None);
        assert!(!report.buckets.is_empty());
        // Grok + Antigravity both lack agent_active_ms in the seed fixture -> 2 excluded.
        assert_eq!(report.coverage.runs_excluded_from_active_hour, 2);
        assert!(
            report
                .coverage
                .notes
                .iter()
                .any(|n| n.code == note::ACTIVE_TIME_MISSING)
        );
        let total_completed_task_runs: u32 = report
            .buckets
            .iter()
            .flat_map(|b| b.cells.iter())
            .map(|c| c.tasks_completed_cost.runs_total)
            .sum();
        let total_window_runs: u32 = report
            .buckets
            .iter()
            .flat_map(|b| b.cells.iter())
            .map(|c| c.measurement.runs_total)
            .sum();
        // Window has 30 runs (26 worker runs minus pre-capture h1 and 40d-old
        // c0, plus 4 coordinator slices in the last 48h).
        // Completed tasks in 7d include ghost_root (which pulls in c0!).
        assert_eq!(total_window_runs, 30);
        assert!(
            total_completed_task_runs > 0,
            "completed tasks in 7d must carry attributed chain runs"
        );
        // Specifically verify ghost_root's out-of-window run (750,800 tokens) is
        // included in tasks_completed_cost across the 7d window.
        let completed_tasks_total: u32 = report
            .buckets
            .iter()
            .flat_map(|b| b.cells.iter())
            .map(|c| c.tasks_completed)
            .sum();
        // 14 seed tasks total: 3 are revisions (b_rev1, b_rev2, c_ghost_rev),
        // 1 completed pre-capture (h_precapture) => 10 completed chain-root tasks in 7d.
        assert_eq!(completed_tasks_total, 10);
    }

    #[test]
    fn usage_series_loads_pre_window_runs_of_in_window_finished_executions() {
        use boss_protocol::{UsageBucketWidth, UsageDimension, UsageFilter};
        use boss_usage_report::{UsageSeriesQuery, build_usage_series_report};

        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let conn = db.connect().unwrap();
        insert_task(&conn, "t_open", &product_id, "chore", None);
        conn.execute(
            "UPDATE tasks SET status = 'active', completed_at = NULL WHERE id = 't_open'",
            [],
        )
        .unwrap();
        insert_run_with_driver(
            &conn,
            "r_early",
            "e_late",
            "t_open",
            "chore_implementation",
            1_000,
            Some("claude"),
        );
        conn.execute(
            "UPDATE work_executions SET finished_at = '5000', model = 'opus' WHERE id = 'e_late'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_runs SET model = 'claude-sonnet-4', input_tokens = 40, output_tokens = 10,
                 cache_creation_tokens = 0, cache_read_tokens = 0 WHERE id = 'r_early'",
            [],
        )
        .unwrap();
        insert_run_with_driver(
            &conn,
            "r_in_window",
            "e_in_window",
            "t_open",
            "chore_implementation",
            4_500,
            Some("claude"),
        );
        conn.execute(
            "UPDATE work_executions SET finished_at = '5000' WHERE id = 'e_in_window'",
            [],
        )
        .unwrap();
        drop(conn);

        let records = db.usage_series_records_for_window(4_000, 6_000).unwrap();
        assert!(
            records
                .runs
                .iter()
                .any(|r| r.run_id == "r_early" && r.run_model.as_deref() == Some("claude-sonnet-4")),
            "the execution's only run predates `since` and must still be loaded for grouping"
        );
        let in_window_count = records.runs.iter().filter(|r| r.run_id == "r_in_window").count();
        assert_eq!(
            in_window_count, 1,
            "an execution created in-window must not be re-fetched as a pre-window extra"
        );
        assert_eq!(records.finished_executions.len(), 2);

        let q = UsageSeriesQuery::builder()
            .since_epoch_s(4_000)
            .until_epoch_s(6_000)
            .generated_at_epoch_s(6_000)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(14 * 86_400)
            .bucket(UsageBucketWidth::Hour)
            .group_by(UsageDimension::Model)
            .filters(vec![
                UsageFilter {
                    dimension: UsageDimension::Model,
                    values: vec!["claude-sonnet-4".into()],
                },
                UsageFilter {
                    dimension: UsageDimension::Coverage,
                    values: vec!["measured".into()],
                },
            ])
            .build();
        let report = build_usage_series_report(&q, &records, None);
        assert_eq!(report.groups, vec!["claude-sonnet-4"]);
        assert_eq!(report.buckets[0].cells[0].executions_completed, 1);
        assert_eq!(
            report.buckets[0].cells[0].measurement.runs_total, 0,
            "the pre-window run is attribution-only"
        );
    }

    #[test]
    fn run_records_filters_by_driver_kind_status_and_orders_newest_first() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let task = create_test_chore(&db, &product_id, "Investigate driver failures");
        let exec_claude = create_ready_chore_execution(&db, &task.id);
        let exec_agy = create_ready_chore_execution(&db, &task.id);
        db.record_execution_launch_config(&exec_claude.id, "claude", "claude-sonnet-5", None)
            .unwrap();
        db.record_execution_launch_config(&exec_agy.id, "agy", "gemini-4-hydrogen-medium", None)
            .unwrap();

        let run_1 = create_run(&db, &exec_claude.id, "failed");
        let run_2 = create_run(&db, &exec_agy.id, "failed");
        let run_3 = create_run(&db, &exec_agy.id, "completed");
        set_tokens(&db, &run_3, 42, 8);
        db.connect()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE work_runs SET created_at = '100', started_at = '101', finished_at = '105' WHERE id = '{run_1}';
                 UPDATE work_runs SET created_at = '200', started_at = '201', finished_at = '202' WHERE id = '{run_2}';
                 UPDATE work_runs SET created_at = '300', started_at = '301', finished_at = '310' WHERE id = '{run_3}';"
            ))
            .unwrap();

        let agy_failed = db
            .run_records(&RunQueryFilter {
                since_epoch_s: Some(100),
                until_epoch_s: Some(400),
                driver: Some("agy"),
                kind: Some("chore_implementation"),
                status: Some("failed"),
                newest_first: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(agy_failed.len(), 1);
        assert_eq!(agy_failed[0].run_id, run_2);
        assert_eq!(agy_failed[0].driver.as_deref(), Some("agy"));
        assert_eq!(agy_failed[0].started_at_epoch_s, Some(201));
        assert_eq!(agy_failed[0].finished_at_epoch_s, Some(202));
        assert_eq!(agy_failed[0].input_tokens, None);

        let newest = db
            .run_records(&RunQueryFilter {
                since_epoch_s: Some(100),
                until_epoch_s: Some(400),
                limit: Some(2),
                newest_first: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            newest.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            vec![run_3.as_str(), run_2.as_str()]
        );
    }

    #[test]
    fn window_query_uses_work_runs_created_at_index_and_stays_fast_for_6000_runs() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let task = create_test_chore(&db, &product_id, "Synthetic load test");
        let exec = create_ready_chore_execution(&db, &task.id);
        db.record_execution_launch_config(&exec.id, "codex", "gpt-5-codex", None)
            .unwrap();

        let conn = db.connect().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, started_at, finished_at)
                     VALUES (?1, ?2, 'worker-1', 'completed', ?3, ?3, ?4)",
                )
                .unwrap();
            let base_ts: i64 = 1_790_000_000;
            // Seed 12,000 runs across 28 days (~6,000 in the recent 14-day window).
            for i in 0..12_000i64 {
                let ts = base_ts + i * 200;
                let id = format!("run_perf_{i:05}");
                stmt.execute(params![id, exec.id, ts.to_string(), (ts + 15).to_string()])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT; ANALYZE;").unwrap();

        let window_end = 1_790_000_000 + 12_000 * 200;
        let window_start = window_end - 14 * 86_400;

        let (sql, values) = compose_run_records_sql(&RunQueryFilter {
            since_epoch_s: Some(window_start),
            until_epoch_s: Some(window_end),
            newest_first: true,
            ..Default::default()
        });
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(rusqlite::params_from_iter(values.iter()), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let plan_text = plan.join(" | ");
        assert!(
            plan_text.contains("work_runs_created_at_idx"),
            "expected window query to use work_runs_created_at_idx, got: {plan_text}"
        );
        assert!(
            !plan_text.contains("USE TEMP B-TREE FOR ORDER BY"),
            "expected index order to avoid temp B-tree sort, got: {plan_text}"
        );
        drop(conn);

        let t0 = std::time::Instant::now();
        let rows = db
            .run_records(&RunQueryFilter {
                since_epoch_s: Some(window_start),
                until_epoch_s: Some(window_end),
                newest_first: true,
                ..Default::default()
            })
            .unwrap();
        let elapsed = t0.elapsed();
        eprintln!(
            "work_runs 14-day window query: {} rows in {:.2}ms (plan: {plan_text})",
            rows.len(),
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(rows.len() >= 6_000);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "14-day window query took too long: {elapsed:?}"
        );
    }

    #[test]
    fn run_records_includes_unmeasured_runs_without_a_tasks_row() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let task = create_test_chore(&db, &product_id, "Ordinary task run");
        let task_exec = create_ready_chore_execution(&db, &task.id);
        let task_run = create_run(&db, &task_exec.id, "completed");
        set_tokens(&db, &task_run, 10, 2);

        let comment_id = "comment_owner_1";
        let auto_id = "auto_owner_1";
        let comparison_id = "cmp_owner_1";
        let answer_exec = db
            .create_answer_agent_execution(comment_id, "https://example.test/repo.git")
            .unwrap();
        let triage_exec = db
            .create_automation_triage_execution(auto_id, "https://example.test/repo.git")
            .unwrap();
        let guide_exec = db
            .create_pr_review_guide_execution(comparison_id, "https://example.test/repo.git")
            .unwrap();
        let answer_run = create_run(&db, &answer_exec.id, "failed");
        let triage_run = create_run(&db, &triage_exec.id, "failed");
        let guide_run = create_run(&db, &guide_exec.id, "orphaned");
        db.connect()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE work_runs SET created_at = '100' WHERE id = '{task_run}';
                 UPDATE work_runs SET created_at = '200' WHERE id = '{answer_run}';
                 UPDATE work_runs SET created_at = '300' WHERE id = '{triage_run}';
                 UPDATE work_runs SET created_at = '400' WHERE id = '{guide_run}';"
            ))
            .unwrap();

        let listed = db
            .run_records(&RunQueryFilter {
                since_epoch_s: Some(50),
                until_epoch_s: Some(500),
                newest_first: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            listed.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            vec![
                guide_run.as_str(),
                triage_run.as_str(),
                answer_run.as_str(),
                task_run.as_str()
            ]
        );

        let answer = listed.iter().find(|r| r.run_id == answer_run).unwrap();
        assert_eq!(answer.execution_kind, "answer_agent");
        assert_eq!(answer.work_item_id, comment_id);
        assert_eq!(answer.work_item_name, comment_id);
        assert_eq!(answer.work_item_short_id, None);
        assert_eq!(answer.input_tokens, None);
        assert_eq!(answer.run_status, "failed");

        let triage = listed.iter().find(|r| r.run_id == triage_run).unwrap();
        assert_eq!(triage.execution_kind, "automation_triage");
        assert_eq!(triage.work_item_id, auto_id);
        assert_eq!(triage.work_item_name, auto_id);
        assert_eq!(triage.work_item_short_id, None);

        let guide = listed.iter().find(|r| r.run_id == guide_run).unwrap();
        assert_eq!(guide.execution_kind, "pr_review_guide");
        assert_eq!(guide.work_item_id, comparison_id);
        assert_eq!(guide.work_item_name, comparison_id);
        assert_eq!(guide.work_item_short_id, None);

        let task_row = listed.iter().find(|r| r.run_id == task_run).unwrap();
        assert_eq!(task_row.work_item_name, "Ordinary task run");
        assert_eq!(task_row.work_item_short_id, task.short_id);

        let by_comment = db
            .run_records(&RunQueryFilter {
                work_item_id: Some(comment_id),
                newest_first: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_comment.len(), 1);
        assert_eq!(by_comment[0].run_id, answer_run);

        let cost_window = db.cost_records_for_window(50, 500).unwrap();
        assert_eq!(
            cost_window.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            vec![task_run.as_str()]
        );
    }
}
