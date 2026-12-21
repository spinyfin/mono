//! Durable ledger of direct engine utility-model calls and their cost projection.
//!
//! A direct utility call (a review guide, a status line, a planner request)
//! has no `work_runs` row, so every cost surface would otherwise miss its
//! spend. Each row of `utility_call_usage` is one identified provider
//! response. The ledger carries no foreign keys: it must outlive the source
//! execution, run and task rows that retention deletes.
//!
//! * **Idempotent.** `call_id` is the provider's response id and is unique, so
//!   recording the same response twice stores it once and rows are immutable.
//!   Two retry responses have two ids and stay two rows.
//! * **Unknown is NULL.** A token class the provider did not report is stored
//!   NULL, never zero and never an estimate. A call with no reported usage at
//!   all records why in `usage_unavailable`.
//! * **Attribution is frozen at record time.** The owning task, the source
//!   execution, the family root and the experiment arms are stored on the row,
//!   so a later retry, retention sweep or arm change cannot move spend. PR
//!   outcome and review round are not stored: the report readers resolve them
//!   at read time, from the owning task and the source execution (see
//!   [`query_utility_call_provenance`]).
//! * **Projection, not new reports.** [`query_utility_cost_records`] and
//!   [`query_utility_usage_records`] map rows onto the existing
//!   [`CostRunRecord`] and [`UsageRunRecord`] shapes, so the cost window, rows,
//!   series, top, task and experiment readouts fold them with the unchanged
//!   builders. A Claude (`anthropic`) call reads with the net input
//!   convention, so cache reads and writes are separate token classes.
//!
//! **Recording boundary.** [`WorkDb::record_utility_call_usage`] is passive
//! storage. `boss_engine_utility_usage` calls it for every utility-model
//! response while the `utility_call_usage_recording` flag is on.

use anyhow::{Result, bail};
use boss_engine_storage_values::CostRunRecord;
use boss_usage_report::{RecordedDriver, UTILITY_CALL_ID_PREFIX, UTILITY_CALL_KIND_PREFIX, UsageRunRecord};
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::WorkDb;

/// Unique migration id for [`migrate`].
pub(super) const MIGRATION_ID: &str = "20261215_1200_utility_call_usage";

/// Provider id whose `input_tokens` exclude cache traffic (the net convention).
const PROVIDER_ANTHROPIC: &str = "anthropic";

/// Reason stored when a call reported no usage and the caller named none.
pub const USAGE_MISSING_REASON: &str = "provider_usage_missing";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS utility_call_usage (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            call_id TEXT NOT NULL UNIQUE,
            utility_task TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            recorded_at INTEGER NOT NULL,
            input_tokens INTEGER,
            output_tokens INTEGER,
            cache_read_tokens INTEGER,
            cache_creation_tokens INTEGER,
            cache_creation_5m_tokens INTEGER,
            cache_creation_1h_tokens INTEGER,
            usage_unavailable TEXT,
            owner_task_id TEXT,
            source_execution_id TEXT,
            family_root_id TEXT,
            experiment_arms TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_utility_call_usage_created_at
            ON utility_call_usage(created_at);
        CREATE INDEX IF NOT EXISTS idx_utility_call_usage_owner
            ON utility_call_usage(owner_task_id) WHERE owner_task_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_utility_call_usage_family
            ON utility_call_usage(family_root_id) WHERE family_root_id IS NOT NULL;",
    )?;
    Ok(())
}

/// One provider response to record. Token fields are `None` when the provider
/// did not report that class.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct UtilityCallUsageInput {
    /// The provider's response id: the idempotency key.
    pub call_id: String,
    /// `UtilityTask` slug of the call.
    pub utility_task: String,
    /// Provider id, for example `anthropic`.
    pub provider: String,
    pub model: String,
    /// When the call completed, in epoch seconds.
    pub created_at_epoch_s: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
    /// Why usage is missing, when it is. Defaults to [`USAGE_MISSING_REASON`]
    /// when every token class is `None`; ignored when any class is present.
    pub usage_unavailable: Option<String>,
    /// The task this call's spend belongs to, when there is one.
    pub owner_task_id: Option<String>,
    /// The execution that triggered the call, when there is one.
    pub source_execution_id: Option<String>,
    /// Explicit family root. Defaults to the owner task's chain root.
    pub family_root_id: Option<String>,
    /// Canonical experiment arm set the call ran under.
    pub experiment_arms: Option<String>,
}

/// Whether [`WorkDb::record_utility_call_usage`] stored a new row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UtilityCallRecorded {
    /// A new ledger row with this id.
    Inserted(i64),
    /// This response was already recorded; the stored row is unchanged.
    Duplicate(i64),
}

fn validate(input: &UtilityCallUsageInput) -> Result<()> {
    for (field, value) in [
        ("call_id", &input.call_id),
        ("utility_task", &input.utility_task),
        ("provider", &input.provider),
        ("model", &input.model),
    ] {
        if value.trim().is_empty() {
            bail!("utility call usage {field} must not be empty");
        }
    }
    for (field, value) in [
        ("input_tokens", input.input_tokens),
        ("output_tokens", input.output_tokens),
        ("cache_read_tokens", input.cache_read_tokens),
        ("cache_creation_tokens", input.cache_creation_tokens),
        ("cache_creation_5m_tokens", input.cache_creation_5m_tokens),
        ("cache_creation_1h_tokens", input.cache_creation_1h_tokens),
    ] {
        if value.is_some_and(|tokens| tokens < 0) {
            bail!("utility call usage {field} must not be negative");
        }
    }
    if let Some(arms) = input.experiment_arms.as_deref()
        && crate::execution::execution_launch_config::parse_arm_set(arms).is_none()
    {
        bail!("utility call usage experiment_arms is not a valid arm set");
    }
    Ok(())
}

impl WorkDb {
    /// The task a utility call about `pr_url` belongs to: the earliest task
    /// recorded against that PR, which is the chain's root. `None` for a PR no
    /// task owns.
    pub fn task_owning_pr(&self, pr_url: &str) -> Result<Option<String>> {
        self.connect()?
            .query_row(
                "SELECT id FROM tasks WHERE pr_url = ?1 ORDER BY created_at ASC, id ASC LIMIT 1",
                [pr_url],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Record one utility-model response. Repeating a `call_id` is a no-op that
    /// reports the stored row; a different response id is a different row.
    pub fn record_utility_call_usage(&self, input: &UtilityCallUsageInput) -> Result<UtilityCallRecorded> {
        validate(input)?;
        let conn = self.connect()?;
        let measured = [
            input.input_tokens,
            input.output_tokens,
            input.cache_read_tokens,
            input.cache_creation_tokens,
        ]
        .iter()
        .any(Option::is_some);
        let usage_unavailable = if measured {
            None
        } else {
            Some(
                input
                    .usage_unavailable
                    .clone()
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or_else(|| USAGE_MISSING_REASON.to_owned()),
            )
        };
        let family_root = match (&input.family_root_id, &input.owner_task_id) {
            (Some(root), _) => Some(root.clone()),
            (None, Some(owner)) => Some(crate::chain_helpers::chain_root(&conn, owner)?),
            (None, None) => None,
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let inserted = conn.execute(
            "INSERT INTO utility_call_usage (
                call_id, utility_task, provider, model, created_at, recorded_at,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                cache_creation_5m_tokens, cache_creation_1h_tokens, usage_unavailable,
                owner_task_id, source_execution_id, family_root_id, experiment_arms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(call_id) DO NOTHING",
            params![
                input.call_id,
                input.utility_task,
                input.provider,
                input.model,
                input.created_at_epoch_s,
                now,
                input.input_tokens,
                input.output_tokens,
                input.cache_read_tokens,
                input.cache_creation_tokens,
                input.cache_creation_5m_tokens,
                input.cache_creation_1h_tokens,
                usage_unavailable,
                input.owner_task_id,
                input.source_execution_id,
                family_root,
                input.experiment_arms,
            ],
        )?;
        if inserted > 0 {
            self.note_usage_changed();
            return Ok(UtilityCallRecorded::Inserted(conn.last_insert_rowid()));
        }
        let existing: i64 = conn.query_row(
            "SELECT id FROM utility_call_usage WHERE call_id = ?1",
            [&input.call_id],
            |row| row.get(0),
        )?;
        Ok(UtilityCallRecorded::Duplicate(existing))
    }
}

/// The projected id of ledger row `id`: both its run id and execution id.
fn projected_id(id: i64) -> String {
    format!("{UTILITY_CALL_ID_PREFIX}{id}")
}

/// `work_item_id` of a call with no owning task: stable per utility task.
fn unowned_work_item(kind: &str) -> String {
    kind.to_owned()
}

fn driver_slug(provider: &str) -> Option<&'static str> {
    (provider == PROVIDER_ANTHROPIC).then_some(boss_protocol::DRIVER_SLUG_CLAUDE)
}

/// Where a ledger call's PR outcome and review round are read from.
pub(super) struct UtilityCallProvenance {
    /// The call's projected execution id.
    pub(super) execution_id: String,
    pub(super) owner_task_id: Option<String>,
    pub(super) source_execution_id: Option<String>,
}

/// Provenance of the ledger calls among `execution_ids`; ids of real
/// executions are ignored.
pub(super) fn query_utility_call_provenance(
    conn: &Connection,
    execution_ids: &[&str],
) -> Result<Vec<UtilityCallProvenance>> {
    let row_ids: Vec<i64> = execution_ids
        .iter()
        .filter_map(|id| id.strip_prefix(UTILITY_CALL_ID_PREFIX)?.parse().ok())
        .collect();
    if row_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, owner_task_id, source_execution_id FROM utility_call_usage
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt.query_map([serde_json::to_string(&row_ids)?], |row| {
        Ok(UtilityCallProvenance {
            execution_id: projected_id(row.get(0)?),
            owner_task_id: row.get(1)?,
            source_execution_id: row.get(2)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

const COST_SELECT_COLUMNS: &str = "SELECT u.id, u.utility_task, u.provider, u.model, u.created_at,
        u.input_tokens, u.output_tokens, u.cache_creation_tokens,
        u.cache_creation_5m_tokens, u.cache_creation_1h_tokens, u.cache_read_tokens,
        u.usage_unavailable, u.owner_task_id, t.name, t.short_id, u.family_root_id,
        u.experiment_arms";

const COST_FROM: &str = "FROM utility_call_usage u LEFT JOIN tasks t ON t.id = u.owner_task_id";

/// Cost records for calls created in `[since, until)`.
pub(super) fn query_utility_cost_records(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<CostRunRecord>> {
    let mut stmt = conn.prepare(&format!(
        "{COST_SELECT_COLUMNS} {COST_FROM} WHERE u.created_at >= ?1 AND u.created_at < ?2 ORDER BY u.created_at ASC, u.id ASC"
    ))?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], map_cost_record)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

/// Cost records for calls owned by any task in the JSON array `task_ids_json`.
pub(super) fn query_utility_cost_records_for_owners(
    conn: &Connection,
    task_ids_json: &str,
) -> Result<Vec<CostRunRecord>> {
    let mut stmt = conn.prepare(&format!(
        "{COST_SELECT_COLUMNS} {COST_FROM}
         WHERE u.owner_task_id IN (SELECT value FROM json_each(?1))
         ORDER BY u.created_at ASC, u.id ASC"
    ))?;
    let rows = stmt.query_map([task_ids_json], map_cost_record)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

fn kind_of(slug: &str) -> String {
    format!("{UTILITY_CALL_KIND_PREFIX}{slug}")
}

fn map_cost_record(row: &Row) -> rusqlite::Result<CostRunRecord> {
    let id: i64 = row.get(0)?;
    let kind = kind_of(&row.get::<_, String>(1)?);
    let provider: String = row.get(2)?;
    let model: String = row.get(3)?;
    let owner: Option<String> = row.get(12)?;
    let stage = boss_usage_report::pipeline_stage_of(&kind, None, None);
    Ok(CostRunRecord {
        // A ledger row has no execution; the report readers resolve provenance
        // through `query_utility_call_provenance`.
        pr_outcome: None,
        review_round: None,
        tool_calls_json: None,
        rounds: None,
        peak_context_tokens: None,
        first_call_context_tokens: None,
        compactions: None,
        inbound_turns: None,
        run_id: projected_id(id),
        execution_id: projected_id(id),
        work_item_id: owner.unwrap_or_else(|| unowned_work_item(&kind)),
        work_item_name: row.get(13)?,
        execution_kind: kind,
        execution_status: "completed".to_owned(),
        run_status: "completed".to_owned(),
        created_at_epoch_s: row.get(4)?,
        work_item_short_id: row.get(14)?,
        model: Some(model.clone()),
        execution_model: Some(model),
        reasoning: None,
        effort_level: None,
        effort_value: None,
        effort_source: None,
        input_tokens: row.get(5)?,
        output_tokens: row.get(6)?,
        cache_creation_tokens: row.get(7)?,
        cache_creation_5m_tokens: row.get(8)?,
        cache_creation_1h_tokens: row.get(9)?,
        cache_read_tokens: row.get(10)?,
        agent_active_ms: None,
        started_at_epoch_s: None,
        finished_at_epoch_s: None,
        driver: driver_slug(&provider).map(str::to_owned),
        usage_unavailable: row.get(11)?,
        pipeline_stage: Some(stage.to_owned()),
        provider_credits: None,
    })
}

const USAGE_SELECT: &str = "SELECT id, utility_task, provider, model, created_at,
        input_tokens, output_tokens, cache_creation_tokens,
        cache_creation_5m_tokens, cache_creation_1h_tokens, cache_read_tokens,
        usage_unavailable, owner_task_id, family_root_id, experiment_arms
     FROM utility_call_usage";

/// Usage records for calls created in `[since, until)`.
pub(super) fn query_utility_usage_records(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<UsageRunRecord>> {
    let mut stmt = conn.prepare(&format!(
        "{USAGE_SELECT} WHERE created_at >= ?1 AND created_at < ?2 ORDER BY created_at ASC, id ASC"
    ))?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], map_usage_record)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

/// Usage records for calls owned by any task in `task_ids_json` that fall
/// outside `[since, until)`: the rest of a chain completed in the window.
pub(super) fn query_utility_usage_records_for_owners_outside(
    conn: &Connection,
    task_ids_json: &str,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<UsageRunRecord>> {
    let mut stmt = conn.prepare(&format!(
        "{USAGE_SELECT}
         WHERE owner_task_id IN (SELECT value FROM json_each(?1))
           AND (created_at < ?2 OR created_at >= ?3)
         ORDER BY created_at ASC, id ASC"
    ))?;
    let rows = stmt.query_map(params![task_ids_json, since_epoch_s, until_epoch_s], map_usage_record)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

fn map_usage_record(row: &Row) -> rusqlite::Result<UsageRunRecord> {
    let id: i64 = row.get(0)?;
    let kind = kind_of(&row.get::<_, String>(1)?);
    let provider: String = row.get(2)?;
    let model: String = row.get(3)?;
    let created_at: i64 = row.get(4)?;
    let owner: Option<String> = row.get(12)?;
    let driver = driver_slug(&provider).map_or(RecordedDriver::Unknown, |slug| {
        RecordedDriver::LaunchTuple(slug.to_owned())
    });
    Ok(UsageRunRecord {
        cost_attribution: Default::default(),
        execution_peers: Vec::new(),
        experiment_family_id: row.get(13)?,
        experiment_arms: row.get(14)?,
        review_member_role: None,
        run_id: projected_id(id),
        run_status: "completed".to_owned(),
        run_created_at_epoch_s: created_at,
        run_host_id: String::new(),
        execution_id: projected_id(id),
        work_item_id: owner.clone().unwrap_or_else(|| unowned_work_item(&kind)),
        execution_kind: kind,
        execution_status: "completed".to_owned(),
        execution_created_at_epoch_s: created_at,
        run_started_at_epoch_s: None,
        run_finished_at_epoch_s: None,
        rounds: None,
        agent_active_ms: None,
        run_model: Some(model.clone()),
        input_tokens: row.get(5)?,
        output_tokens: row.get(6)?,
        cache_creation_tokens: row.get(7)?,
        cache_creation_5m_tokens: row.get(8)?,
        cache_creation_1h_tokens: row.get(9)?,
        cache_read_tokens: row.get(10)?,
        usage_unavailable: row.get(11)?,
        first_call_context_tokens: None,
        first_call_cache_write_tokens: None,
        peak_context_tokens: None,
        compactions: None,
        inbound_turns: None,
        tool_calls_json: None,
        provider_credits: None,
        active_timing: None,
        execution_started_at_epoch_s: None,
        execution_finished_at_epoch_s: None,
        execution_pr_url: None,
        execution_host_id: None,
        driver,
        execution_model: Some(model),
        execution_effort: None,
        execution_effort_value: None,
        execution_effort_source: None,
        execution_run_done_outcome: None,
        execution_error_text: None,
        execution_abandon_reason: None,
        execution_launch_failed: false,
        owning_task_id: owner,
    })
}

/// A ledger row read for the family and experiment readouts.
pub(super) struct FamilyUtilityCall {
    pub(super) run: CostRunRecord,
    /// The family's ledger root, when the call belongs to a listed family.
    pub(super) root: Option<String>,
    pub(super) arms: Option<String>,
    /// The family's merge time in epoch seconds, when merged.
    pub(super) merged_at_s: Option<i64>,
}

/// Calls of the families in `roots_table` (`cycle_root_id` column), by family.
/// `only_merged` reads merged families up to merge; otherwise open families
/// are read up to now and merged ones up to merge. With `with_arm_events` the
/// read also returns armed calls whose family is not in `roots_table`.
pub(super) fn query_family_utility_calls(
    conn: &Connection,
    roots_table: &str,
    only_merged: bool,
    with_arm_events: bool,
) -> Result<Vec<FamilyUtilityCall>> {
    let membership = if with_arm_events {
        "WHERE u.experiment_arms IS NOT NULL OR r.cycle_root_id IS NOT NULL"
    } else if only_merged {
        "WHERE r.cycle_root_id IS NOT NULL AND o.merged_at IS NOT NULL AND u.created_at <= CAST(o.merged_at AS INTEGER)"
    } else {
        "WHERE r.cycle_root_id IS NOT NULL"
    };
    let mut stmt = conn.prepare(&format!(
        "{COST_SELECT_COLUMNS}, r.cycle_root_id, o.merged_at
         {COST_FROM}
         LEFT JOIN (SELECT DISTINCT cycle_root_id FROM {roots_table}) r ON r.cycle_root_id = u.family_root_id
         LEFT JOIN pr_family_outcomes o ON o.work_item_id = r.cycle_root_id
         {membership}"
    ))?;
    let rows = stmt.query_map([], |row| {
        Ok(FamilyUtilityCall {
            run: map_cost_record(row)?,
            arms: row.get(16)?,
            root: row.get(17)?,
            merged_at_s: row.get_ref(18)?.as_str_or_null()?.and_then(|s| s.parse::<i64>().ok()),
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

/// Armed calls created in `[since, until)`, for the experiment event stream.
pub(super) fn query_armed_utility_calls(
    conn: &Connection,
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
) -> Result<Vec<(CostRunRecord, String)>> {
    let mut stmt = conn.prepare(&format!(
        "{COST_SELECT_COLUMNS} {COST_FROM}
         WHERE u.experiment_arms IS NOT NULL
           AND (?1 IS NULL OR u.created_at >= ?1) AND (?2 IS NULL OR u.created_at < ?2)"
    ))?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], |row| {
        Ok((map_cost_record(row)?, row.get::<_, String>(16)?))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

#[cfg(test)]
#[path = "utility_call_usage_tests.rs"]
mod tests;
