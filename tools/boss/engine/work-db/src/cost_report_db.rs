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

#[path = "cost_attribution.rs"]
pub(crate) mod attribution;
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

/// [`COST_RECORD_COLUMNS`] plus the launch-time driver reasoning effort and the
/// run's tool-call summary. Used only by the cost window/top read; callers that
/// append their own columns keep using [`COST_RECORD_COLUMNS`] so their
/// positional indexes stay stable.
pub(crate) static COST_RECORD_COLUMNS_WITH_EFFORT: LazyLock<String> =
    LazyLock::new(|| format!("{COST_RECORD_COLUMNS}, we.effort_value, we.effort_source, wr.tool_calls_json"));

pub(crate) fn map_cost_run_record(row: &Row) -> rusqlite::Result<CostRunRecord> {
    Ok(CostRunRecord {
        review_round: None,
        pr_outcome: None,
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
        effort_value: None,
        effort_source: None,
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
        tool_calls_json: None,
    })
}

/// [`map_cost_run_record`] for [`COST_RECORD_COLUMNS_WITH_EFFORT`].
pub(crate) fn map_cost_run_record_with_effort(row: &Row) -> rusqlite::Result<CostRunRecord> {
    let mut run = map_cost_run_record(row)?;
    let effort_source: Option<String> = row.get(29)?;
    run.effort_value =
        boss_protocol::reported_effort_value(row.get::<_, Option<String>>(28)?.as_deref(), effort_source.as_deref());
    run.effort_source = effort_source;
    run.tool_calls_json = row.get(30)?;
    Ok(run)
}

/// Reads stage provenance appended immediately after `COST_RECORD_COLUMNS`
/// (column 28 = `review_role`, column 29 = `created_via`).
pub(crate) fn map_staged_cost_run_record(row: &Row) -> rusqlite::Result<CostRunRecord> {
    let mut run = map_cost_run_record(row)?;
    let role = row.get_ref(28)?.as_str_or_null()?;
    let created_via = row.get_ref(29)?.as_str_or_null()?;
    run.pipeline_stage = Some(boss_usage_report::pipeline_stage_of(&run.execution_kind, role, created_via).to_owned());
    Ok(run)
}

/// Migration id for [`USAGE_WINDOW_INDEX_SQL`].
pub(super) const USAGE_WINDOW_INDEX_MIGRATION_ID: &str = "20261123_1830_work_runs_created_at_epoch_idx";

/// Historical single-column `work_runs(CAST(created_at AS INTEGER))` index
/// migration kept intact for existing databases. Superseded by
/// `20261130_1940_work_runs_created_at_idx`, which creates the composite
/// `work_runs_created_at_idx ON work_runs(CAST(created_at AS INTEGER), id)`
/// (avoiding a temp B-tree sort for ordered run-history reads) and drops
/// `work_runs_created_at_epoch_idx`.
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

/// Migration id for [`EXPERIMENT_DURATION_INDEXES_SQL`].
pub(super) const EXPERIMENT_DURATION_INDEXES_MIGRATION_ID: &str =
    "20261214_0125_work_executions_experiment_duration_indexes";

/// Partial indexes that keep experiment duration reads off the unattributed
/// fleet: recorded-arm executions share a covering `(window, kind,
/// experiment_arms)` index, while key-less NULL-arm executions are probed by
/// `work_item_id` / `owner_task_id` from `pr_family_outcomes` without scanning
/// non-family rows.
pub(super) const EXPERIMENT_DURATION_INDEXES_SQL: &str = "
    CREATE INDEX IF NOT EXISTS work_executions_experiment_arms_window_idx
        ON work_executions(CAST(COALESCE(started_at, created_at) AS INTEGER), kind, experiment_arms)
        WHERE experiment_arms IS NOT NULL;
    CREATE INDEX IF NOT EXISTS work_executions_null_arms_work_item_idx
        ON work_executions(work_item_id, CAST(COALESCE(started_at, created_at) AS INTEGER))
        WHERE experiment_arms IS NULL;
    CREATE INDEX IF NOT EXISTS work_executions_null_arms_owner_task_idx
        ON work_executions(owner_task_id, CAST(COALESCE(started_at, created_at) AS INTEGER))
        WHERE experiment_arms IS NULL AND owner_task_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS work_runs_duration_covering_idx
        ON work_runs(execution_id, id, agent_active_ms, host_id, experiment_matches);";

pub(super) fn migrate_experiment_duration_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(EXPERIMENT_DURATION_INDEXES_SQL)?;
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
    {launch_failed},
    we.effort_value,
    we.effort_source
"
    )
});

fn map_launch_driver(raw: Option<String>, model: Option<String>) -> RecordedDriver {
    raw.filter(|slug| !slug.is_empty())
        .map_or(RecordedDriver::Unknown, |slug| {
            if model.as_deref().is_some_and(|model| !model.is_empty()) {
                RecordedDriver::LaunchTuple(slug)
            } else {
                RecordedDriver::Resolved(slug)
            }
        })
}

fn map_usage_run_record(row: &Row) -> rusqlite::Result<UsageRunRecord> {
    let driver = map_launch_driver(row.get(25)?, row.get(26)?);
    let execution_effort_source: Option<String> = row.get(41)?;
    let execution_effort_value = boss_protocol::reported_effort_value(
        row.get::<_, Option<String>>(40)?.as_deref(),
        execution_effort_source.as_deref(),
    );
    Ok(UsageRunRecord {
        cost_attribution: Default::default(),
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
        execution_effort_value,
        execution_effort_source,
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
        active_timing: None,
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
pub(crate) fn fill_resolved_drivers_with_cache<'a>(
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
                && !execution_id.starts_with(boss_usage_report::UTILITY_CALL_ID_PREFIX)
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
pub(crate) fn fill_resolved_cost_drivers<'a>(db: &WorkDb, records: impl IntoIterator<Item = &'a mut CostRunRecord>) {
    let mut records: Vec<&mut CostRunRecord> = records
        .into_iter()
        .filter(|record| record.driver.as_deref().is_none_or(str::is_empty))
        .collect();
    if records.is_empty() {
        return;
    }
    let mut recorded: Vec<RecordedDriver> = vec![RecordedDriver::Unknown; records.len()];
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
        record.driver = driver.slug().map(str::to_owned);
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
    out.extend(crate::utility_call_usage::query_utility_cost_records_for_owners(
        conn,
        &query_ensure::id_array(task_ids),
    )?);
    crate::provider_credits::attach_cost_record_credits(conn, &mut out)?;
    attribution::fill_cost(conn, &mut out)?;
    Ok(out)
}

/// Execution columns of [`UsageExecutionRecord`] in field order of
/// [`map_usage_execution_record`]. `error_sql` is the error-text expression:
/// the usage path falls back to `work_runs.error_text`, the experiment
/// duration path does not.
fn execution_columns(error_sql: &str) -> String {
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
    {error_sql},
    CASE WHEN we.status = 'abandoned' THEN (
        SELECT a.reason_code
          FROM task_status_audit a
         WHERE a.work_item_id = we.work_item_id
           AND a.property = 'execution_abandoned'
           AND a.execution_id = we.id
         ORDER BY a.id DESC
         LIMIT 1
    ) END,
    {launch_failed},
    we.effort_value,
    we.effort_source
"
    )
}

static USAGE_EXECUTION_COLUMNS: LazyLock<String> = LazyLock::new(|| execution_columns(usage_execution_error_sql()));

fn map_duration_execution_record(row: &Row) -> rusqlite::Result<UsageDurationExecutionRecord> {
    let driver = map_launch_driver(row.get(9)?, row.get(10)?);
    let execution_effort_source: Option<String> = row.get(20)?;
    let execution_effort_value = boss_protocol::reported_effort_value(
        row.get::<_, Option<String>>(19)?.as_deref(),
        execution_effort_source.as_deref(),
    );
    Ok(UsageDurationExecutionRecord {
        cost_attribution: Default::default(),
        timing: None,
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
        execution_effort_value,
        execution_effort_source,
        execution_run_done_outcome: row.get(15)?,
        execution_error_text: row.get(16)?,
        execution_abandon_reason: row.get(17)?,
        execution_launch_failed: row.get::<_, i64>(18)? != 0,
        experiment_arms: row.get(12)?,
        review_member_role: row.get(13)?,
        owning_task_id: row.get(14)?,
        experiment_family_root: None,
    })
}

fn map_duration_run_record(row: &Row, include_experiment_matches: bool) -> rusqlite::Result<UsageDurationRunRecord> {
    Ok(UsageDurationRunRecord {
        execution_id: row.get(0)?,
        run_id: row.get(1)?,
        agent_active_ms: row.get(2)?,
        active_time_complete: None,
        active_timing: None,
        experiment_matches: if include_experiment_matches {
            row.get::<_, Option<String>>(4)?
                .as_deref()
                .and_then(|text| execution_launch_config::parse_run_experiment_matches(text).0)
        } else {
            None
        },
    })
}

/// Experiment-duration error text: cancel reason and `last_error` only.
/// The `work_runs.error_text` fallback stays on [`usage_execution_error_sql`]
/// for `boss cost` rows/series, not this lean projection.
fn duration_error_sql() -> &'static str {
    "NULLIF(COALESCE(
        CASE WHEN we.status = 'cancelled' THEN NULLIF(TRIM(we.cancel_reason), '') END,
        NULLIF(TRIM(we.last_error), '')
    ), '')"
}

static DURATION_EXECUTION_COLUMNS: LazyLock<String> = LazyLock::new(|| execution_columns(duration_error_sql()));

/// Existing `boss cost` duration window: same columns as series executions,
/// including the `work_runs.error_text` fallback.
pub(crate) fn duration_window_sql() -> String {
    duration_window_select(&USAGE_EXECUTION_COLUMNS, false, false, None)
}

fn implementation_kinds_sql() -> &'static str {
    "we.kind IN ('task_implementation','chore_implementation','revision_implementation','investigation_implementation')"
}

/// Conservative SQL for [`boss_usage_report::pipeline_stage_of`]. Rows that
/// pass still go through the Rust classifier; this only keeps the projection
/// off the rest of the fleet.
fn duration_stage_predicate_sql(primary_stage: &str) -> Option<String> {
    let impl_kinds = implementation_kinds_sql();
    let sql = match primary_stage {
        "filed_work" => format!(
            "{impl_kinds}
             AND (t.created_via IS NULL OR (
                t.created_via NOT GLOB '{ci}*'
                AND t.created_via NOT GLOB '{review}*'
                AND t.created_via NOT GLOB '{conflict}*'
                AND t.created_via NOT GLOB '{recovery}*'
                AND t.created_via NOT GLOB '{progression}*'
             ))",
            ci = boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
            review = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
            conflict = boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
            recovery = boss_protocol::CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
            progression = boss_protocol::CREATED_VIA_PROGRESSION_PREFIX,
        ),
        "ci_fix_revision" => format!(
            "(we.kind = 'ci_remediation' OR ({impl_kinds} AND t.created_via GLOB '{ci}*'))",
            ci = boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
        ),
        "pre_merge_review" => {
            "we.kind = 'pr_review' AND (m.role IS NULL OR m.role NOT IN ('supervisor','post_merge_reviewer'))"
                .to_owned()
        }
        "post_merge_review" => "we.kind = 'pr_review' AND m.role = 'post_merge_reviewer'".to_owned(),
        "review_supervisor" => "we.kind = 'pr_review' AND m.role = 'supervisor'".to_owned(),
        "review_guide" => "we.kind = 'pr_review_guide'".to_owned(),
        "progression" => "we.kind = 'progression'".to_owned(),
        "conflict_revision" => format!(
            "(we.kind = 'conflict_resolution' OR ({impl_kinds} AND (t.created_via GLOB '{conflict}*' OR t.created_via GLOB '{recovery}*')))",
            conflict = boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
            recovery = boss_protocol::CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
        ),
        "post_merge_follow_up" => format!(
            "{impl_kinds} AND t.created_via GLOB '{prefix}*'",
            prefix = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
        ),
        "review_finding_revision" => format!(
            "{impl_kinds} AND t.created_via GLOB '{review}*' AND t.created_via NOT GLOB '{post}*'",
            review = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
            post = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
        ),
        "progression_minted_work" => format!(
            "{impl_kinds} AND t.created_via GLOB '{prefix}*'",
            prefix = boss_protocol::CREATED_VIA_PROGRESSION_PREFIX,
        ),
        "automation_triage" => "we.kind = 'automation_triage'".to_owned(),
        "answer_agent" => "we.kind = 'answer_agent'".to_owned(),
        "project_design" => "we.kind = 'project_design'".to_owned(),
        "product_design" => "we.kind = 'product_design'".to_owned(),
        _ => return None,
    };
    Some(sql)
}

fn duration_window_from_sql(
    execution_columns: &str,
    task_columns: &str,
    member_join: &str,
    task_joins: &str,
) -> String {
    format!(
        "SELECT {execution_columns}{task_columns}
         FROM work_executions we
         {member_join}
         {task_joins}"
    )
}

#[derive(bon::Builder)]
struct UsageWindowSpec<'a> {
    since_epoch_s: i64,
    until_epoch_s: i64,
    include_tokens: bool,
    include_experiment_matches: bool,
    experiment_key: Option<&'a str>,
    primary_stage: Option<&'a str>,
}

fn duration_window_select(
    execution_columns: &str,
    include_task_columns: bool,
    restrict_experiment_families: bool,
    primary_stage: Option<&str>,
) -> String {
    let stage_predicate = primary_stage.and_then(duration_stage_predicate_sql);
    let stage_filter = stage_predicate
        .as_deref()
        .map(|predicate| format!("AND ({predicate})"))
        .unwrap_or_default();
    let need_task = include_task_columns
        || stage_predicate
            .as_deref()
            .is_some_and(|predicate| predicate.contains(" t."));
    let need_member = stage_predicate
        .as_deref()
        .is_some_and(|predicate| predicate.contains(" m."));
    let task_columns = if include_task_columns {
        ", t.created_via, t.parent_task_id, t.kind"
    } else {
        ""
    };
    let task_joins = if need_task {
        "LEFT JOIN tasks t ON t.id = we.work_item_id"
    } else {
        ""
    };
    let member_join = if need_member {
        "LEFT JOIN pr_review_batch_members m ON m.execution_id = we.id"
    } else {
        ""
    };
    let from = duration_window_from_sql(execution_columns, task_columns, member_join, task_joins);
    let window = "CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) >= ?1
           AND CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) < ?2";
    let order = if include_task_columns {
        ""
    } else {
        "ORDER BY CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) ASC, we.id ASC"
    };
    if restrict_experiment_families {
        // Split on `experiment_arms IS NOT NULL` vs `IS NULL` so each branch
        // uses its own partial index and never scans unattributed non-family
        // rows:
        // - Non-null arms scan `work_executions_experiment_arms_window_idx`
        //   (covering `window`, `kind`, and `experiment_arms`). Recorded-key
        //   rows short-circuit; non-null arm sets lacking the key probe
        //   `pr_family_outcomes` by PK.
        // - NULL arms drive from `pr_family_outcomes` (roots + one generation
        //   of children, plus `owner_task_id` for review guides) into
        //   `work_executions_null_arms_work_item_idx` /
        //   `work_executions_null_arms_owner_task_idx`.
        let include_owner_arm = matches!(primary_stage, None | Some("review_guide"));
        let non_null_owner_predicate = if include_owner_arm {
            "OR (we.owner_task_id IS NOT NULL AND (
                 EXISTS (SELECT 1 FROM pr_family_outcomes o WHERE o.work_item_id = we.owner_task_id)
                 OR EXISTS (
                     SELECT 1 FROM tasks ot
                     JOIN pr_family_outcomes o ON o.work_item_id = ot.parent_task_id
                     WHERE ot.id = we.owner_task_id AND ot.parent_task_id IS NOT NULL
                 )
             ))"
        } else {
            ""
        };
        let null_root_arm = format!(
            "UNION ALL
             SELECT {execution_columns}{task_columns}
             FROM pr_family_outcomes o
             CROSS JOIN work_executions we ON we.work_item_id = o.work_item_id
             {member_join}
             {task_joins}
             WHERE we.experiment_arms IS NULL
               AND {window}
               {stage_filter}"
        );
        // Probe `tasks c` via the covering `idx_tasks_parent_kind_id` index and
        // `work_executions_null_arms_work_item_idx` before fetching `tasks t`
        // so families with no NULL-arm executions never touch either table.
        let null_child_arm = format!(
            "UNION ALL
             SELECT {execution_columns}{task_columns}
             FROM pr_family_outcomes o
             CROSS JOIN tasks c ON c.parent_task_id = o.work_item_id
             CROSS JOIN work_executions we ON we.work_item_id = c.id
             {member_join}
             {task_joins}
             WHERE we.experiment_arms IS NULL
               AND {window}
               {stage_filter}"
        );
        let null_owner_arms = if include_owner_arm {
            format!(
                "UNION ALL
                 SELECT {execution_columns}{task_columns}
                 FROM pr_family_outcomes o
                 CROSS JOIN work_executions we ON we.owner_task_id = o.work_item_id
                 {member_join}
                 {task_joins}
                 WHERE we.experiment_arms IS NULL
                   AND we.owner_task_id IS NOT NULL
                   AND {window}
                   {stage_filter}
                 UNION ALL
                 SELECT {execution_columns}{task_columns}
                 FROM pr_family_outcomes o
                 CROSS JOIN tasks ot ON ot.parent_task_id = o.work_item_id
                 CROSS JOIN work_executions we ON we.owner_task_id = ot.id
                 {member_join}
                 {task_joins}
                 WHERE we.experiment_arms IS NULL
                   AND we.owner_task_id IS NOT NULL
                   AND {window}
                   {stage_filter}"
            )
        } else {
            String::new()
        };
        format!(
            "{from}
             WHERE we.experiment_arms IS NOT NULL
               AND {window}
               {stage_filter}
               AND (
                   json_extract(we.experiment_arms, ?3) IS NOT NULL
                   OR EXISTS (SELECT 1 FROM pr_family_outcomes o WHERE o.work_item_id = we.work_item_id)
                   OR (t.parent_task_id IS NOT NULL AND EXISTS (SELECT 1 FROM pr_family_outcomes o WHERE o.work_item_id = t.parent_task_id))
                   {non_null_owner_predicate}
               )
             {null_root_arm}
             {null_child_arm}
             {null_owner_arms}"
        )
    } else {
        format!(
            "{from}
             WHERE {window}
               {stage_filter}
             {order}"
        )
    }
}

// Count all recorded-key rows without task/member joins; subtract the selected
// recorded-key rows below. Besides saving a second classification pass, this
// includes rows whose stage predicate evaluated to SQL NULL.
const DURATION_RECORDED_COUNT_SQL: &str = "SELECT COUNT(*) FROM work_executions we
    WHERE CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) >= ?1
      AND CAST(COALESCE(we.started_at, we.created_at) AS INTEGER) < ?2
      AND we.experiment_arms IS NOT NULL
      AND json_extract(we.experiment_arms, ?3) IS NOT NULL";

struct DurationTaskContext {
    created_via: Option<String>,
    parent_task_id: Option<String>,
    task_kind: Option<String>,
}

fn map_duration_task_context(row: &Row) -> rusqlite::Result<DurationTaskContext> {
    Ok(DurationTaskContext {
        created_via: row.get(21)?,
        parent_task_id: row.get(22)?,
        task_kind: row.get(23)?,
    })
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
    t.created_via,
    t.deleted_at IS NOT NULL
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
    t.created_via,
    t.deleted_at IS NOT NULL
"
    )
}

fn map_usage_task_record(row: &Row, roots: &HashMap<String, String>) -> rusqlite::Result<UsageTaskRecord> {
    let task_id: String = row.get(0)?;
    let chain_root_id = roots.get(&task_id).cloned().unwrap_or_else(|| task_id.clone());
    Ok(UsageTaskRecord {
        created_via: row.get(14)?,
        deleted: row.get(15)?,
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
        clauses.push(format!(
            "(we.driver = ?{} OR we.driver IS NULL OR we.driver = '')",
            values.len()
        ));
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
        let p = values.len();
        // Drive owner-scoped reads from `work_executions` (via its
        // `work_item_id` and `owner_task_id` indexes) and seek `work_runs` by
        // `execution_id`, rather than scanning `work_runs_created_at_idx`.
        clauses.push(format!(
            "wr.execution_id IN (
                SELECT id FROM work_executions WHERE work_item_id = ?{p}
                UNION
                SELECT id FROM work_executions WHERE owner_task_id = ?{p}
            )"
        ));
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let unwindowed_owner_read =
        filter.work_item_id.is_some() && filter.since_epoch_s.is_none() && filter.until_epoch_s.is_none();
    let order_expr = if unwindowed_owner_read {
        // Unary `+` keeps the planner from scanning `work_runs_created_at_idx`
        // end-to-end just to avoid sorting a single owner's runs.
        "+CAST(wr.created_at AS INTEGER)"
    } else {
        "CAST(wr.created_at AS INTEGER)"
    };
    let order_sql = if filter.newest_first {
        format!("ORDER BY {order_expr} DESC, wr.id DESC")
    } else {
        format!("ORDER BY {order_expr} ASC, wr.id ASC")
    };
    let limit_sql = if let Some(limit) = filter.limit.filter(|_| filter.driver.is_none()) {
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
        drop(stmt);
        drop(conn);
        self.resolve_cost_record_drivers(&mut out);
        if let Some(driver) = filter.driver {
            // Resolve before filtering and limiting: failures before launch may
            // have no launch tuple but still belong to this driver.
            out.retain(|record| record.driver.as_deref() == Some(driver));
            if let Some(limit) = filter.limit {
                out.truncate(limit as usize);
            }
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
        self.usage_window_records(UsageWindowSpec {
            since_epoch_s,
            until_epoch_s,
            include_tokens: true,
            include_experiment_matches: false,
            experiment_key: None,
            primary_stage: None,
        })
        .map(|(records, _)| records)
    }

    /// The same execution timing projection without token-window rows. Used by
    /// experiment outcomes, whose family token cohort is read separately.
    /// `include_experiment_matches` projects `work_runs.experiment_matches`;
    /// skip it unless the experiment has a launch-time run predicate.
    ///
    /// When `experiment_key` is set, the window keeps executions that recorded
    /// that key as well as key-less executions whose work item (or review-guide
    /// owner) belongs to a family in `pr_family_outcomes` (roots plus one
    /// generation of children). `primary_stage` keeps the projection on the
    /// affected stage; dropped off-stage rows that recorded the key are
    /// returned as `off_stage_executions` so they remain a named exclusion.
    pub fn usage_duration_records_for_window(
        &self,
        since_epoch_s: i64,
        until_epoch_s: i64,
        include_experiment_matches: bool,
        experiment_key: Option<&str>,
        primary_stage: Option<&str>,
    ) -> Result<(UsageWindowRecords, u64)> {
        self.usage_window_records(UsageWindowSpec {
            since_epoch_s,
            until_epoch_s,
            include_tokens: false,
            include_experiment_matches,
            experiment_key,
            primary_stage,
        })
    }

    fn usage_window_records(&self, spec: UsageWindowSpec<'_>) -> Result<(UsageWindowRecords, u64)> {
        let UsageWindowSpec {
            since_epoch_s,
            until_epoch_s,
            include_tokens,
            include_experiment_matches,
            experiment_key,
            primary_stage,
        } = spec;
        let mut runs;
        let mut duration_executions;
        let mut duration_runs;
        let timing_since;
        let mut tasks = Vec::new();
        let off_stage_executions;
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
            runs = if include_tokens {
                tx.prepare(&sql)?
                    .query_map(params![since_epoch_s, until_epoch_s], map_usage_run_record)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            if include_tokens {
                runs.extend(coordinator_usage::query_coordinator_usage_records(
                    &tx,
                    since_epoch_s,
                    until_epoch_s,
                )?);
                runs.extend(crate::utility_call_usage::query_utility_usage_records(
                    &tx,
                    since_epoch_s,
                    until_epoch_s,
                )?);
            }

            let include_task_columns = !include_tokens;
            let restrict_families = !include_tokens && experiment_key.is_some();
            let duration_sql = if include_tokens {
                duration_window_sql()
            } else {
                duration_window_select(
                    &DURATION_EXECUTION_COLUMNS,
                    include_task_columns,
                    restrict_families,
                    primary_stage,
                )
            };
            let mut duration_bind: Vec<rusqlite::types::Value> = vec![since_epoch_s.into(), until_epoch_s.into()];
            if let Some(key) = experiment_key.filter(|_| restrict_families) {
                duration_bind.push(format!("$.{key}").into());
            }
            let mut task_contexts: Vec<Option<DurationTaskContext>> = Vec::new();
            duration_executions = {
                let mut stmt = tx.prepare(&duration_sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(duration_bind.iter()), |row| {
                    let execution = map_duration_execution_record(row)?;
                    let ctx = if include_task_columns {
                        Some(map_duration_task_context(row)?)
                    } else {
                        None
                    };
                    Ok((execution, ctx))
                })?;
                let mut executions = Vec::new();
                let mut seen_execution_ids = HashSet::new();
                for row in rows {
                    let (execution, ctx) = row?;
                    if seen_execution_ids.insert(execution.execution_id.clone()) {
                        executions.push(execution);
                        task_contexts.push(ctx);
                    }
                }
                executions
            };
            off_stage_executions =
                if restrict_families && primary_stage.and_then(duration_stage_predicate_sql).is_some() {
                    let recorded: u64 = tx.query_row(
                        DURATION_RECORDED_COUNT_SQL,
                        rusqlite::params_from_iter(duration_bind.iter()),
                        |row| row.get(0),
                    )?;
                    let selected = duration_executions
                        .iter()
                        .filter(|execution| {
                            execution
                                .experiment_arms
                                .as_deref()
                                .and_then(|arms| serde_json::from_str::<serde_json::Value>(arms).ok())
                                .and_then(|arms| experiment_key.and_then(|key| arms.get(key).cloned()))
                                .is_some_and(|arm| !arm.is_null())
                        })
                        .count() as u64;
                    recorded.saturating_sub(selected)
                } else {
                    0
                };
            timing_since = read_metadata_epoch(&tx, crate::HOST_TIMING_SINCE_METADATA_KEY)?;
            let mut timing_indices = Vec::new();
            let mut timing_windows = Vec::new();
            for (idx, execution) in duration_executions.iter().enumerate() {
                if let (Some(start), Some(end)) = (
                    execution.execution_started_at_epoch_s,
                    execution.execution_finished_at_epoch_s,
                ) && start >= 0
                    && end >= start
                    && let (Some(start), Some(end)) = (start.checked_mul(1000), end.checked_mul(1000))
                {
                    timing_indices.push(idx);
                    timing_windows.push(crate::host_timing::ExecutionTimingWindow {
                        host_id: execution
                            .execution_host_id
                            .as_deref()
                            .unwrap_or(boss_protocol::LOCAL_HOST_ID),
                        start_wall_unix_ms: start,
                        end_wall_unix_ms: end,
                    });
                }
            }
            let projected_timings = crate::host_timing::project_execution_timings(&tx, &timing_windows, timing_since)?;
            for (idx, timing) in timing_indices.into_iter().zip(projected_timings) {
                duration_executions[idx].timing = Some(timing);
            }
            let duration_ids: Vec<&str> = duration_executions.iter().map(|e| e.execution_id.as_str()).collect();
            let mut run_host_by_id = HashMap::new();
            duration_runs = if duration_ids.is_empty() {
                Vec::new()
            } else {
                let mut rows = tx
                    .prepare(if include_experiment_matches {
                        "SELECT wr.execution_id, wr.id, wr.agent_active_ms, wr.host_id, wr.experiment_matches
                         FROM work_runs wr
                         WHERE wr.execution_id IN (SELECT value FROM json_each(?1))"
                    } else {
                        "SELECT wr.execution_id, wr.id, wr.agent_active_ms, wr.host_id
                         FROM work_runs wr
                         WHERE wr.execution_id IN (SELECT value FROM json_each(?1))"
                    })?
                    .query_map([query_ensure::id_array(&duration_ids)], |row| {
                        let run = map_duration_run_record(row, include_experiment_matches)?;
                        if let Some(host) = row.get::<_, Option<String>>(3)?.filter(|host| !host.is_empty()) {
                            run_host_by_id.insert(run.run_id.clone(), host);
                        }
                        Ok(run)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows.sort_unstable_by(|a, b| a.run_id.cmp(&b.run_id));
                rows
            };

            // A run's turns happened on the host that ran it. `work_runs.host_id`
            // is preserved per run, while `work_executions.host_id` is
            // overwritten on every run start, so the execution host is only a
            // fallback for legacy rows whose run host is empty.
            let exec_host_by_id: HashMap<&str, &str> = duration_executions
                .iter()
                .map(|e| {
                    (
                        e.execution_id.as_str(),
                        e.execution_host_id
                            .as_deref()
                            .filter(|h| !h.is_empty())
                            .unwrap_or(boss_protocol::LOCAL_HOST_ID),
                    )
                })
                .collect();
            let mut active_targets: Vec<crate::turn_timing::RunActiveTimingTarget<'_>> = Vec::new();
            let mut seen_active_runs: HashSet<&str> = HashSet::new();
            for run in &duration_runs {
                if seen_active_runs.insert(run.run_id.as_str()) {
                    let host_id = run_host_by_id
                        .get(run.run_id.as_str())
                        .map(String::as_str)
                        .unwrap_or_else(|| {
                            exec_host_by_id
                                .get(run.execution_id.as_str())
                                .copied()
                                .unwrap_or(boss_protocol::LOCAL_HOST_ID)
                        });
                    active_targets.push(crate::turn_timing::RunActiveTimingTarget {
                        run_id: run.run_id.as_str(),
                        host_id,
                        recorded_agent_active_ms: run.agent_active_ms,
                    });
                }
            }
            for run in &runs {
                if !boss_protocol::is_coordinator_usage_kind(&run.execution_kind)
                    && !boss_usage_report::is_utility_call_kind(&run.execution_kind)
                    && seen_active_runs.insert(run.run_id.as_str())
                {
                    let host_id = if !run.run_host_id.is_empty() {
                        run.run_host_id.as_str()
                    } else {
                        run.execution_host_id
                            .as_deref()
                            .filter(|h| !h.is_empty())
                            .unwrap_or(boss_protocol::LOCAL_HOST_ID)
                    };
                    active_targets.push(crate::turn_timing::RunActiveTimingTarget {
                        run_id: run.run_id.as_str(),
                        host_id,
                        recorded_agent_active_ms: run.agent_active_ms,
                    });
                }
            }
            let projected_active = crate::turn_timing::project_run_active_timings(&tx, &active_targets, timing_since)?;
            if !projected_active.is_empty() {
                for run in &mut duration_runs {
                    if let Some(timing) = projected_active.get(run.run_id.as_str()) {
                        run.active_time_complete = Some(timing.complete);
                        run.active_timing = Some(timing.clone());
                    }
                }
                for run in &mut runs {
                    if let Some(timing) = projected_active.get(run.run_id.as_str()) {
                        run.active_timing = Some(timing.clone());
                    }
                }
            }

            if include_tokens {
                let mut work_item_ids: Vec<&str> = runs
                    .iter()
                    .filter(|run| !boss_protocol::is_coordinator_usage_kind(&run.execution_kind))
                    .filter(|run| {
                        !boss_usage_report::is_utility_call_kind(&run.execution_kind) || run.owning_task_id.is_some()
                    })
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
                let sql = format!(
                    "SELECT {task_columns}
                     FROM tasks t
                     LEFT JOIN products p ON p.id = t.product_id
                     LEFT JOIN projects pr ON pr.id = t.project_id
                     WHERE t.id IN (SELECT value FROM json_each(?1))
                     ORDER BY t.id",
                    task_columns = usage_task_columns()
                );
                tasks = tx
                    .prepare(&sql)?
                    .query_map([query_ensure::id_array(&task_ids)], |row| {
                        map_usage_task_record(row, &roots)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut guide_indices = Vec::new();
                for (idx, execution) in duration_executions.iter_mut().enumerate() {
                    if execution.execution_kind == boss_protocol::ExecutionKind::PrReviewGuide.as_str() {
                        if let Some(owner) = execution.owning_task_id.as_deref() {
                            execution.experiment_family_root =
                                Some(roots.get(owner).cloned().unwrap_or_else(|| owner.to_owned()));
                        } else {
                            guide_indices.push(idx);
                        }
                    } else {
                        let id = execution.work_item_id.as_str();
                        execution.experiment_family_root =
                            Some(roots.get(id).cloned().unwrap_or_else(|| id.to_owned()));
                    }
                }
                if !guide_indices.is_empty() {
                    let inputs: Vec<(boss_protocol::ExecutionKind, &str)> = guide_indices
                        .iter()
                        .map(|&idx| {
                            (
                                boss_protocol::ExecutionKind::PrReviewGuide,
                                duration_executions[idx].work_item_id.as_str(),
                            )
                        })
                        .collect();
                    let guide_roots = chain_helpers::experiment_family_roots(&tx, &inputs)?;
                    for (idx, root) in guide_indices.into_iter().zip(guide_roots) {
                        duration_executions[idx].experiment_family_root = Some(root);
                    }
                }
            } else {
                // Duration-only: family root from the joined parent, and tasks
                // from the same row, so the window does not re-walk every chain
                // or re-fetch every task through json_each. Review-guide owners
                // join that same chain-root walk so a source-series root that is
                // not itself the chain root still maps to the family.
                let mut walk_ids = Vec::new();
                let mut walk_indices = Vec::new();
                let mut guide_owner_indices = Vec::new();
                let mut guide_indices = Vec::new();
                for (idx, execution) in duration_executions.iter().enumerate() {
                    if execution.execution_kind == boss_protocol::ExecutionKind::PrReviewGuide.as_str() {
                        if let Some(owner) = execution.owning_task_id.as_deref() {
                            walk_ids.push(owner.to_owned());
                            guide_owner_indices.push(idx);
                        } else {
                            guide_indices.push(idx);
                        }
                        continue;
                    }
                    match task_contexts.get(idx).and_then(|ctx| ctx.as_ref()) {
                        Some(ctx) if ctx.parent_task_id.is_none() => {}
                        Some(_) => {
                            walk_ids.push(execution.work_item_id.clone());
                            walk_indices.push(idx);
                        }
                        None => {}
                    }
                }
                let roots = if walk_ids.is_empty() {
                    HashMap::new()
                } else {
                    let walk_refs: Vec<&str> = walk_ids.iter().map(String::as_str).collect();
                    chain_helpers::chain_roots(&tx, &walk_refs)?
                };
                for execution in duration_executions.iter_mut() {
                    if execution.execution_kind == boss_protocol::ExecutionKind::PrReviewGuide.as_str() {
                        continue;
                    }
                    execution.experiment_family_root = Some(execution.work_item_id.clone());
                }
                for idx in walk_indices {
                    let id = duration_executions[idx].work_item_id.as_str();
                    duration_executions[idx].experiment_family_root =
                        Some(roots.get(id).cloned().unwrap_or_else(|| id.to_owned()));
                }
                for idx in guide_owner_indices {
                    if let Some(owner) = duration_executions[idx].owning_task_id.clone() {
                        duration_executions[idx].experiment_family_root =
                            Some(roots.get(&owner).cloned().unwrap_or(owner));
                    }
                }
                if !guide_indices.is_empty() {
                    let inputs: Vec<(boss_protocol::ExecutionKind, &str)> = guide_indices
                        .iter()
                        .map(|&idx| {
                            (
                                boss_protocol::ExecutionKind::PrReviewGuide,
                                duration_executions[idx].work_item_id.as_str(),
                            )
                        })
                        .collect();
                    let guide_roots = chain_helpers::experiment_family_roots(&tx, &inputs)?;
                    for (idx, root) in guide_indices.into_iter().zip(guide_roots) {
                        duration_executions[idx].experiment_family_root = Some(root);
                    }
                }
                let mut seen_tasks = HashSet::new();
                for (execution, ctx) in duration_executions.iter().zip(task_contexts.iter()) {
                    let Some(ctx) = ctx else {
                        continue;
                    };
                    if ctx.task_kind.is_none() {
                        continue;
                    }
                    if !seen_tasks.insert(execution.work_item_id.clone()) {
                        continue;
                    }
                    tasks.push(UsageTaskRecord {
                        created_via: ctx.created_via.clone(),
                        deleted: false,
                        task_id: execution.work_item_id.clone(),
                        name: String::new(),
                        kind: ctx.task_kind.clone().unwrap_or_default(),
                        status: String::new(),
                        product_id: String::new(),
                        chain_root_id: execution
                            .experiment_family_root
                            .clone()
                            .unwrap_or_else(|| execution.work_item_id.clone()),
                        run_count_all_time: 0,
                        short_id: None,
                        product_name: None,
                        project_id: None,
                        project_name: None,
                        pr_url: None,
                        completed_at_epoch_s: None,
                        reasoning: None,
                        effort_level: None,
                    });
                }
                duration_executions.sort_unstable_by(|a, b| {
                    let a_at = a.execution_started_at_epoch_s.unwrap_or(a.execution_created_at_epoch_s);
                    let b_at = b.execution_started_at_epoch_s.unwrap_or(b.execution_created_at_epoch_s);
                    a_at.cmp(&b_at).then_with(|| a.execution_id.cmp(&b.execution_id))
                });
            }
            if include_tokens {
                // Cost rows expose these dimensions for both tokens and duration.
                // Experiment outcomes request timing only and never group by PR
                // or review provenance, so avoid reading unused attribution there.
                attribution::fill_executions(
                    &tx,
                    duration_executions
                        .iter_mut()
                        .map(|e| (e.execution_id.as_str(), &mut e.cost_attribution)),
                )?;
                fill_execution_peers(&tx, &mut runs)?;
                fill_review_guide_families(&tx, &mut runs)?;
                attribution::fill_usage(&tx, &mut runs)?;
                crate::provider_credits::attach_usage_record_credits(&tx, &mut runs)?;
            }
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
        Ok((
            UsageWindowRecords {
                host_timing_since_epoch_s: timing_since,
                runs,
                tasks,
                duration_executions,
                duration_runs,
                chain_executions: Vec::new(),
            },
            off_stage_executions,
        ))
    }

    /// Everything the series builder needs for `[since_epoch_s, until_epoch_s)`,
    /// read in one snapshot:
    ///
    /// * every `work_runs` row created in `[since, until)` (seeking
    ///   `work_runs_created_at_idx`),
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
            runs.extend(crate::utility_call_usage::query_utility_usage_records(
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
                // Utility calls owned by a chain member carry no run row, so
                // their out-of-window spend joins the chain by owner.
                let member_ids: Vec<&str> = chain_members.iter().map(|(id, _, _)| id.as_str()).collect();
                runs.extend(
                    crate::utility_call_usage::query_utility_usage_records_for_owners_outside(
                        &tx,
                        &query_ensure::id_array(&member_ids),
                        since_epoch_s,
                        until_epoch_s,
                    )?,
                );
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
                .filter(|run| {
                    !boss_usage_report::is_utility_call_kind(&run.execution_kind) || run.owning_task_id.is_some()
                })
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
            attribution::fill_executions(
                &tx,
                finished_executions
                    .iter_mut()
                    .map(|e| (e.execution_id.as_str(), &mut e.cost_attribution)),
            )?;
            fill_execution_peers(&tx, &mut runs)?;
            fill_review_guide_families(&tx, &mut runs)?;
            attribution::fill_usage(&tx, &mut runs)?;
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
        let columns = &*COST_RECORD_COLUMNS_WITH_EFFORT;
        let sql = format!(
            "SELECT {columns}
             FROM {source}
             WHERE CAST(wr.created_at AS INTEGER) >= ?1 AND CAST(wr.created_at AS INTEGER) < ?2
             ORDER BY wr.created_at ASC, wr.id ASC"
        );
        let mut out = tx
            .prepare(&sql)?
            .query_map(params![since_epoch_s, until_epoch_s], map_cost_run_record_with_effort)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.extend(coordinator_usage::query_coordinator_cost_records(
            &tx,
            since_epoch_s,
            until_epoch_s,
        )?);
        out.extend(crate::utility_call_usage::query_utility_cost_records(
            &tx,
            since_epoch_s,
            until_epoch_s,
        )?);
        crate::provider_credits::attach_cost_record_credits(&tx, &mut out)?;
        attribution::fill_cost(&tx, &mut out)?;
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
#[path = "cost_report_run_history_tests.rs"]
mod run_history_tests;

#[cfg(test)]
#[path = "cost_report_db_tests.rs"]
mod tests;
