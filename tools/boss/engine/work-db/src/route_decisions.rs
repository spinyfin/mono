//! Durable ledger of router decisions (`route_decisions`).
//!
//! Each row captures the summary columns of one routing decision for an
//! execution plus a JSON snapshot of the decision inputs and candidate
//! verdicts. Summary columns live as long as the execution (`ON DELETE CASCADE`
//! on `work_executions(id)`), while the JSON snapshot is cleared to `NULL`
//! after [`ROUTE_DECISION_SNAPSHOT_RETENTION_DAYS`] (30 days), matching quota
//! history retention.
//!
//! All functions take plain column values and a JSON string so this storage
//! module has no dependency on the router policy crate.

use rusqlite::types::Value;

use super::*;

/// Ledger id of the migration that creates `route_decisions`.
pub(crate) const MIGRATION_ID: &str = "20261214_0710_route_decisions";

/// How long route decision input/candidate snapshots are retained before being
/// cleared to `NULL`. Matches [`crate::DRIVER_QUOTA_RETENTION_DAYS`].
pub const ROUTE_DECISION_SNAPSHOT_RETENTION_DAYS: i64 = 30;

/// Retention duration for route decision snapshots in seconds (`30 * 86_400`).
pub const ROUTE_DECISION_SNAPSHOT_RETENTION_SECS: i64 = ROUTE_DECISION_SNAPSHOT_RETENTION_DAYS * 86_400;

/// Default row cap for [`WorkDb::list_route_decisions`] when `filter.limit` is `None`.
pub const DEFAULT_ROUTE_DECISION_LIST_LIMIT: u32 = 200;

/// Hard upper bound for [`WorkDb::list_route_decisions`] page size.
pub const MAX_ROUTE_DECISION_LIST_LIMIT: u32 = 10_000;

pub const ROUTE_MODE_SHADOW: &str = "shadow";
pub const ROUTE_MODE_ENFORCE: &str = "enforce";

pub const ROUTE_LAUNCH_OUTCOME_STARTED: &str = "started";
pub const ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF: &str = "failed_before_brief";

const COLUMNS: &str = "id, execution_id, decided_at, mode, policy_digest, work_class, band, tier, \
    chosen_driver, chosen_model, chosen_effort, basis, legacy_driver, wait_reason, \
    next_eligible_at, launch_outcome, trial_key, trial_arm, snapshot_json";

/// Idempotent: creates `route_decisions` and its query/retention indexes.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS route_decisions (
             id               INTEGER PRIMARY KEY AUTOINCREMENT,
             execution_id     TEXT    NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
             decided_at       INTEGER NOT NULL,
             mode             TEXT    NOT NULL,
             policy_digest    TEXT    NOT NULL,
             work_class       TEXT    NOT NULL,
             band             TEXT    NOT NULL,
             tier             TEXT    NOT NULL,
             chosen_driver    TEXT,
             chosen_model     TEXT,
             chosen_effort    TEXT,
             basis            TEXT    NOT NULL,
             legacy_driver    TEXT,
             wait_reason      TEXT,
             next_eligible_at INTEGER,
             launch_outcome   TEXT,
             trial_key        TEXT,
             trial_arm        TEXT,
             snapshot_json    TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_route_decisions_execution_id
             ON route_decisions (execution_id, id);
         CREATE INDEX IF NOT EXISTS idx_route_decisions_decided_at
             ON route_decisions (decided_at DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_route_decisions_snapshot_retention
             ON route_decisions (decided_at)
             WHERE snapshot_json IS NOT NULL;",
    )?;
    Ok(())
}

/// One stored routing decision row.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteDecision {
    pub id: i64,
    pub execution_id: String,
    pub decided_at: i64,
    pub mode: String,
    pub policy_digest: String,
    pub work_class: String,
    pub band: String,
    pub tier: String,
    pub chosen_driver: Option<String>,
    pub chosen_model: Option<String>,
    pub chosen_effort: Option<String>,
    pub basis: String,
    pub legacy_driver: Option<String>,
    pub wait_reason: Option<String>,
    pub next_eligible_at: Option<i64>,
    pub launch_outcome: Option<String>,
    pub trial_key: Option<String>,
    pub trial_arm: Option<String>,
    /// JSON payload holding the input snapshot and candidate list, or `None`
    /// after the 30-day snapshot clearing pass has run on this row.
    pub snapshot_json: Option<String>,
}

impl RouteDecision {
    fn matches_outcome(&self, input: &RecordRouteDecisionInput) -> bool {
        self.mode == input.mode
            && self.policy_digest == input.policy_digest
            && self.work_class == input.work_class
            && self.band == input.band
            && self.tier == input.tier
            && self.chosen_driver == input.chosen_driver
            && self.chosen_model == input.chosen_model
            && self.chosen_effort == input.chosen_effort
            && self.basis == input.basis
            && self.legacy_driver == input.legacy_driver
            && self.wait_reason == input.wait_reason
            && self.next_eligible_at == input.next_eligible_at
            && self.trial_key == input.trial_key
            && self.trial_arm == input.trial_arm
            // A cleared snapshot has no explanation left to compare.
            && self
                .snapshot_json
                .as_deref()
                .is_none_or(|latest| legacy_explanation(latest) == legacy_explanation(&input.snapshot_json))
    }
}

/// Why the legacy path decided as it did: the reason and exclusions a snapshot
/// records under `legacy`.
fn legacy_explanation(snapshot_json: &str) -> (serde_json::Value, serde_json::Value) {
    let snapshot: serde_json::Value = serde_json::from_str(snapshot_json).unwrap_or_default();
    let legacy = &snapshot["legacy"];
    (
        legacy["reason"].clone(),
        legacy["split_at_decision"]["exclusions"].clone(),
    )
}

/// Plain column values and serialized snapshot JSON for recording a decision.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RecordRouteDecisionInput {
    pub execution_id: String,
    #[builder(default = boss_engine_utils::epoch_time::now_epoch_secs())]
    pub decided_at: i64,
    pub mode: String,
    pub policy_digest: String,
    pub work_class: String,
    pub band: String,
    pub tier: String,
    pub chosen_driver: Option<String>,
    pub chosen_model: Option<String>,
    pub chosen_effort: Option<String>,
    pub basis: String,
    pub legacy_driver: Option<String>,
    pub wait_reason: Option<String>,
    pub next_eligible_at: Option<i64>,
    pub trial_key: Option<String>,
    pub trial_arm: Option<String>,
    /// JSON string containing the input snapshot and candidate list.
    pub snapshot_json: String,
}

/// Result of [`WorkDb::record_route_decision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordRouteDecisionOutcome {
    /// A new row was written because this execution had no prior decision,
    /// its outcome changed from the latest decision, or its latest decision
    /// already recorded a launch outcome.
    Inserted(RouteDecision),
    /// The latest decision for this execution already had the same outcome
    /// (and no launch outcome yet), so no new row was written.
    Unchanged(RouteDecision),
}

impl RecordRouteDecisionOutcome {
    pub fn decision(&self) -> &RouteDecision {
        match self {
            Self::Inserted(decision) | Self::Unchanged(decision) => decision,
        }
    }

    pub fn id(&self) -> i64 {
        self.decision().id
    }

    pub fn was_inserted(&self) -> bool {
        matches!(self, Self::Inserted(_))
    }
}

/// Optional filters for [`WorkDb::list_route_decisions`].
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteDecisionFilter {
    /// Filter by `chosen_driver`.
    pub driver: Option<String>,
    /// Filter by `work_class`.
    pub work_class: Option<String>,
    /// Filter by `band`.
    pub band: Option<String>,
    /// Filter by `basis`.
    pub basis: Option<String>,
    /// Filter by `mode`.
    pub mode: Option<String>,
    /// Filter by `trial_key`.
    pub trial_key: Option<String>,
    /// Filter by `launch_outcome`.
    pub launch_outcome: Option<String>,
    /// Inclusive lower bound on `decided_at` (Unix epoch seconds).
    pub since_epoch_s: Option<i64>,
    /// Inclusive upper bound on `decided_at` (Unix epoch seconds).
    pub until_epoch_s: Option<i64>,
    /// Maximum number of rows to return (`None` uses
    /// [`DEFAULT_ROUTE_DECISION_LIST_LIMIT`]; capped at
    /// [`MAX_ROUTE_DECISION_LIST_LIMIT`]).
    pub limit: Option<u32>,
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<RouteDecision> {
    Ok(RouteDecision {
        id: row.get(0)?,
        execution_id: row.get(1)?,
        decided_at: row.get(2)?,
        mode: row.get(3)?,
        policy_digest: row.get(4)?,
        work_class: row.get(5)?,
        band: row.get(6)?,
        tier: row.get(7)?,
        chosen_driver: row.get(8)?,
        chosen_model: row.get(9)?,
        chosen_effort: row.get(10)?,
        basis: row.get(11)?,
        legacy_driver: row.get(12)?,
        wait_reason: row.get(13)?,
        next_eligible_at: row.get(14)?,
        launch_outcome: row.get(15)?,
        trial_key: row.get(16)?,
        trial_arm: row.get(17)?,
        snapshot_json: row.get(18)?,
    })
}

fn validate_non_empty(field: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "route decision {field} must not be empty");
    Ok(())
}

fn validate_input(input: &RecordRouteDecisionInput) -> Result<()> {
    validate_non_empty("execution_id", &input.execution_id)?;
    validate_non_empty("mode", &input.mode)?;
    validate_non_empty("policy_digest", &input.policy_digest)?;
    validate_non_empty("work_class", &input.work_class)?;
    validate_non_empty("band", &input.band)?;
    validate_non_empty("tier", &input.tier)?;
    validate_non_empty("basis", &input.basis)?;
    serde_json::from_str::<serde::de::IgnoredAny>(&input.snapshot_json)
        .context("route decision snapshot_json must be valid JSON")?;
    Ok(())
}

fn latest_for_execution_on(conn: &Connection, execution_id: &str) -> Result<Option<RouteDecision>> {
    conn.query_row(
        &format!(
            "SELECT {COLUMNS}
               FROM route_decisions
              WHERE execution_id = ?1
              ORDER BY id DESC
              LIMIT 1"
        ),
        [execution_id],
        map_row,
    )
    .optional()
    .map_err(Into::into)
}

/// Record a route decision inside an existing write transaction, writing a new
/// row only when the execution has no prior decision, its outcome changed from
/// the latest row, or the latest row already carries a recorded launch outcome.
pub(crate) fn record_route_decision_in_tx(
    conn: &Connection,
    input: &RecordRouteDecisionInput,
) -> Result<RecordRouteDecisionOutcome> {
    validate_input(input)?;
    if let Some(latest) = latest_for_execution_on(conn, &input.execution_id)?
        && latest.launch_outcome.is_none()
        && latest.matches_outcome(input)
    {
        return Ok(RecordRouteDecisionOutcome::Unchanged(latest));
    }
    conn.execute(
        "INSERT INTO route_decisions (
             execution_id, decided_at, mode, policy_digest, work_class, band, tier,
             chosen_driver, chosen_model, chosen_effort, basis, legacy_driver,
             wait_reason, next_eligible_at, launch_outcome, trial_key, trial_arm, snapshot_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16, ?17)",
        params![
            input.execution_id,
            input.decided_at,
            input.mode,
            input.policy_digest,
            input.work_class,
            input.band,
            input.tier,
            input.chosen_driver,
            input.chosen_model,
            input.chosen_effort,
            input.basis,
            input.legacy_driver,
            input.wait_reason,
            input.next_eligible_at,
            input.trial_key,
            input.trial_arm,
            input.snapshot_json,
        ],
    )?;
    let id = conn.last_insert_rowid();
    Ok(RecordRouteDecisionOutcome::Inserted(RouteDecision {
        id,
        execution_id: input.execution_id.clone(),
        decided_at: input.decided_at,
        mode: input.mode.clone(),
        policy_digest: input.policy_digest.clone(),
        work_class: input.work_class.clone(),
        band: input.band.clone(),
        tier: input.tier.clone(),
        chosen_driver: input.chosen_driver.clone(),
        chosen_model: input.chosen_model.clone(),
        chosen_effort: input.chosen_effort.clone(),
        basis: input.basis.clone(),
        legacy_driver: input.legacy_driver.clone(),
        wait_reason: input.wait_reason.clone(),
        next_eligible_at: input.next_eligible_at,
        launch_outcome: None,
        trial_key: input.trial_key.clone(),
        trial_arm: input.trial_arm.clone(),
        snapshot_json: Some(input.snapshot_json.clone()),
    }))
}

/// Update `launch_outcome` on the latest decision for `execution_id` inside an
/// existing write transaction. Returns `Some(decision_id)` if a row was
/// updated, or `None` if the execution has no recorded decisions.
pub(crate) fn update_latest_launch_outcome_in_tx(
    conn: &Connection,
    execution_id: &str,
    launch_outcome: &str,
) -> Result<Option<i64>> {
    validate_non_empty("launch_outcome", launch_outcome)?;
    let Some(decision_id) = conn
        .query_row(
            "SELECT id FROM route_decisions WHERE execution_id = ?1 ORDER BY id DESC LIMIT 1",
            [execution_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE route_decisions SET launch_outcome = ?2 WHERE id = ?1",
        params![decision_id, launch_outcome],
    )?;
    Ok(Some(decision_id))
}

/// Clear `snapshot_json` to `NULL` for rows strictly older than
/// `older_than_epoch_s` inside an existing write transaction, preserving all
/// summary columns.
pub(crate) fn clear_snapshots_before_in_tx(conn: &Connection, older_than_epoch_s: i64) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE route_decisions
            SET snapshot_json = NULL
          WHERE snapshot_json IS NOT NULL
            AND decided_at < ?1",
        [older_than_epoch_s],
    )?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record a route decision for an execution with change-only semantics.
    ///
    /// A new row is inserted only when the execution has no prior decision,
    /// any summary outcome field differs from its latest decision, or its
    /// latest decision already has a recorded `launch_outcome` (so a retry
    /// never overwrites an earlier launch failure). Varying `decided_at` or
    /// `snapshot_json` alone does not write a new row.
    pub fn record_route_decision(&self, input: &RecordRouteDecisionInput) -> Result<RecordRouteDecisionOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = record_route_decision_in_tx(&tx, input)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Record the launch outcome (e.g. `"started"` or `"failed_before_brief"`)
    /// on one decision row identified by `decision_id`. Returns `true` if the
    /// row existed and was updated.
    pub fn update_route_decision_launch_outcome(&self, decision_id: i64, launch_outcome: &str) -> Result<bool> {
        validate_non_empty("launch_outcome", launch_outcome)?;
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE route_decisions SET launch_outcome = ?2 WHERE id = ?1",
            params![decision_id, launch_outcome],
        )?;
        Ok(updated > 0)
    }

    /// Record the launch outcome on the latest decision for `execution_id`.
    /// Returns the updated decision's `id`, or `None` if no decision exists for
    /// that execution.
    pub fn update_latest_route_decision_launch_outcome(
        &self,
        execution_id: &str,
        launch_outcome: &str,
    ) -> Result<Option<i64>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated_id = update_latest_launch_outcome_in_tx(&tx, execution_id, launch_outcome)?;
        tx.commit()?;
        Ok(updated_id)
    }

    /// Return all recorded decisions for one execution, oldest first
    /// (`ORDER BY id ASC`).
    pub fn list_route_decisions_for_execution(&self, execution_id: &str) -> Result<Vec<RouteDecision>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS}
               FROM route_decisions
              WHERE execution_id = ?1
              ORDER BY id ASC"
        ))?;
        let rows = stmt.query_map([execution_id], map_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Return the most recent decision for one execution, if any.
    pub fn latest_route_decision_for_execution(&self, execution_id: &str) -> Result<Option<RouteDecision>> {
        let conn = self.connect()?;
        latest_for_execution_on(&conn, execution_id)
    }

    /// List decisions matching `filter`, newest first
    /// (`ORDER BY decided_at DESC, id DESC`).
    pub fn list_route_decisions(&self, filter: &RouteDecisionFilter) -> Result<Vec<RouteDecision>> {
        let limit = filter.limit.unwrap_or(DEFAULT_ROUTE_DECISION_LIST_LIMIT);
        anyhow::ensure!(
            limit <= MAX_ROUTE_DECISION_LIST_LIMIT,
            "route decision list limit {limit} exceeds maximum {MAX_ROUTE_DECISION_LIST_LIMIT}"
        );
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut sql = format!("SELECT {COLUMNS} FROM route_decisions WHERE 1 = 1");
        let mut bind: Vec<Value> = Vec::new();

        if let Some(driver) = &filter.driver {
            bind.push(Value::Text(driver.clone()));
            sql.push_str(&format!(" AND chosen_driver = ?{}", bind.len()));
        }
        if let Some(work_class) = &filter.work_class {
            bind.push(Value::Text(work_class.clone()));
            sql.push_str(&format!(" AND work_class = ?{}", bind.len()));
        }
        if let Some(band) = &filter.band {
            bind.push(Value::Text(band.clone()));
            sql.push_str(&format!(" AND band = ?{}", bind.len()));
        }
        if let Some(basis) = &filter.basis {
            bind.push(Value::Text(basis.clone()));
            sql.push_str(&format!(" AND basis = ?{}", bind.len()));
        }
        if let Some(mode) = &filter.mode {
            bind.push(Value::Text(mode.clone()));
            sql.push_str(&format!(" AND mode = ?{}", bind.len()));
        }
        if let Some(trial_key) = &filter.trial_key {
            bind.push(Value::Text(trial_key.clone()));
            sql.push_str(&format!(" AND trial_key = ?{}", bind.len()));
        }
        if let Some(launch_outcome) = &filter.launch_outcome {
            bind.push(Value::Text(launch_outcome.clone()));
            sql.push_str(&format!(" AND launch_outcome = ?{}", bind.len()));
        }
        if let Some(since_epoch_s) = filter.since_epoch_s {
            bind.push(Value::Integer(since_epoch_s));
            sql.push_str(&format!(" AND decided_at >= ?{}", bind.len()));
        }
        if let Some(until_epoch_s) = filter.until_epoch_s {
            bind.push(Value::Integer(until_epoch_s));
            sql.push_str(&format!(" AND decided_at <= ?{}", bind.len()));
        }

        bind.push(Value::Integer(i64::from(limit)));
        sql.push_str(&format!(" ORDER BY decided_at DESC, id DESC LIMIT ?{}", bind.len()));

        let conn = self.connect()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), map_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Clear `snapshot_json` on every decision strictly older than
    /// [`ROUTE_DECISION_SNAPSHOT_RETENTION_DAYS`] (30 days) relative to
    /// `now_epoch_s`, keeping all summary columns intact. Idempotent; returns
    /// the number of snapshots cleared.
    pub fn clear_expired_route_decision_snapshots(&self, now_epoch_s: i64) -> Result<usize> {
        let cutoff = now_epoch_s.saturating_sub(ROUTE_DECISION_SNAPSHOT_RETENTION_SECS);
        self.clear_route_decision_snapshots_before(cutoff)
    }

    /// Clear `snapshot_json` on every decision with `decided_at < older_than_epoch_s`,
    /// keeping all summary columns intact. Idempotent; returns the number of
    /// snapshots cleared.
    pub fn clear_route_decision_snapshots_before(&self, older_than_epoch_s: i64) -> Result<usize> {
        let conn = self.connect()?;
        clear_snapshots_before_in_tx(&conn, older_than_epoch_s)
    }
}

#[cfg(test)]
#[path = "route_decisions_tests.rs"]
mod tests;
