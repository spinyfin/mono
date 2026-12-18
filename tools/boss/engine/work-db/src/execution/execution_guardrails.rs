//! Durable execution guardrail evidence: wait lifecycle/expiry and stale-worker
//! reap transitions.
//!
//! Two additive tables record execution-scoped guardrail evidence without
//! altering any timeout, reap, or wait policy:
//!
//! - `execution_declared_waits` gives each worker wait declaration a durable id,
//!   a monotonic per-execution generation, explicit deadline and lifecycle state
//!   (`active`, `renewed`, `cancelled`, `expired`), and enforces at most one
//!   active wait per execution.
//! - `execution_guardrail_events` stores typed, idempotent events keyed by a
//!   unique `event_key` with separate `occurred_at` (e.g. a wait's deadline)
//!   and `observed_at` (when expiry or reap was actually observed).
//!
//! `metadata['execution_guardrails_since']` records when instrumentation was
//! first installed so downstream reports treat pre-coverage executions with no
//! events as unknown coverage rather than zero events.

use std::fmt;
use std::str::FromStr;

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261204_1729_execution_guardrails";

/// `metadata.key` stamped once when the guardrail tables are created.
/// Executions created before this unix-seconds timestamp predate guardrail
/// instrumentation and must not be counted as having zero events.
pub const EXECUTION_GUARDRAILS_SINCE_METADATA_KEY: &str = "execution_guardrails_since";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_declared_waits (
            id TEXT PRIMARY KEY NOT NULL,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            generation INTEGER NOT NULL CHECK (generation >= 1),
            proposal_id TEXT,
            reason TEXT NOT NULL,
            waiting_on TEXT,
            declared_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            granted_secs INTEGER NOT NULL CHECK (granted_secs > 0),
            declared_after_seq INTEGER,
            state TEXT NOT NULL CHECK (state IN ('active', 'renewed', 'cancelled', 'expired')),
            superseded_by_generation INTEGER,
            ended_at INTEGER,
            observed_expired_at INTEGER,
            end_reason TEXT,
            UNIQUE (execution_id, generation)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS execution_declared_waits_one_active_per_exec_idx
            ON execution_declared_waits(execution_id)
            WHERE state = 'active';
        CREATE INDEX IF NOT EXISTS execution_declared_waits_active_expiry_idx
            ON execution_declared_waits(state, expires_at)
            WHERE state = 'active';
        CREATE INDEX IF NOT EXISTS execution_declared_waits_execution_state_idx
            ON execution_declared_waits(execution_id, state, generation);

        CREATE TABLE IF NOT EXISTS execution_guardrail_events (
            id TEXT PRIMARY KEY NOT NULL,
            event_key TEXT NOT NULL UNIQUE,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            event_kind TEXT NOT NULL CHECK (event_kind IN ('stale_reap', 'stale_reap_cleanup_failed', 'wait_expired')),
            occurred_at INTEGER NOT NULL,
            observed_at INTEGER NOT NULL,
            wait_id TEXT REFERENCES execution_declared_waits(id) ON DELETE SET NULL,
            wait_generation INTEGER,
            reap_path TEXT,
            cleanup_stage TEXT,
            detail TEXT,
            details_json TEXT
        );
        CREATE INDEX IF NOT EXISTS execution_guardrail_events_execution_kind_idx
            ON execution_guardrail_events(execution_id, event_kind);
        CREATE INDEX IF NOT EXISTS execution_guardrail_events_kind_occurred_idx
            ON execution_guardrail_events(event_kind, occurred_at);",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, CAST(strftime('%s', 'now') AS INTEGER))",
        params![EXECUTION_GUARDRAILS_SINCE_METADATA_KEY],
    )?;
    Ok(())
}

/// Typed guardrail event kinds persisted in `execution_guardrail_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionGuardrailEventKind {
    /// A successful stale-worker reap transition (`work_executions` atomically
    /// transitioned to `orphaned` by the stale-worker sweep). At most one per
    /// execution.
    StaleReap,
    /// Physical teardown or lease cleanup failed after a stale-reap transition.
    /// Recorded separately so cleanup failures or retries never inflate
    /// `StaleReap` counts.
    StaleReapCleanupFailed,
    /// A worker-declared wait reached or passed its deadline without an earlier
    /// cancellation or superseding renewal.
    WaitExpired,
}

impl ExecutionGuardrailEventKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StaleReap => "stale_reap",
            Self::StaleReapCleanupFailed => "stale_reap_cleanup_failed",
            Self::WaitExpired => "wait_expired",
        }
    }
}

impl fmt::Display for ExecutionGuardrailEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExecutionGuardrailEventKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "stale_reap" => Ok(Self::StaleReap),
            "stale_reap_cleanup_failed" => Ok(Self::StaleReapCleanupFailed),
            "wait_expired" => Ok(Self::WaitExpired),
            other => bail!("unknown execution guardrail event kind: {other}"),
        }
    }
}

/// Lifecycle state of one durable `execution_declared_waits` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DurableWaitState {
    Active,
    Renewed,
    Cancelled,
    Expired,
}

impl DurableWaitState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Renewed => "renewed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for DurableWaitState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DurableWaitState {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "active" => Ok(Self::Active),
            "renewed" => Ok(Self::Renewed),
            "cancelled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            other => bail!("unknown durable wait state: {other}"),
        }
    }
}

/// Which stale-worker sweep path triggered a stale-reap transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StaleReapPath {
    TmuxAutoReap,
    CadenceFallback,
}

impl StaleReapPath {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TmuxAutoReap => "tmux_auto_reap",
            Self::CadenceFallback => "cadence_fallback",
        }
    }
}

impl fmt::Display for StaleReapPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StaleReapPath {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "tmux_auto_reap" => Ok(Self::TmuxAutoReap),
            "cadence_fallback" => Ok(Self::CadenceFallback),
            other => bail!("unknown stale-reap path: {other}"),
        }
    }
}

/// Which physical cleanup step failed after a stale-reap transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StaleReapCleanupStage {
    PaneTeardown,
    LeaseRelease,
}

impl StaleReapCleanupStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PaneTeardown => "pane_teardown",
            Self::LeaseRelease => "lease_release",
        }
    }
}

impl fmt::Display for StaleReapCleanupStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StaleReapCleanupStage {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pane_teardown" => Ok(Self::PaneTeardown),
            "lease_release" => Ok(Self::LeaseRelease),
            other => bail!("unknown stale-reap cleanup stage: {other}"),
        }
    }
}

/// Deterministic unique key for a stale-reap decision (at most one per execution).
pub fn stale_reap_event_key(execution_id: &str) -> String {
    format!("stale_reap:{execution_id}")
}

/// Deterministic unique key for a physical cleanup failure after a stale reap.
pub fn stale_reap_cleanup_failed_event_key(execution_id: &str, stage: StaleReapCleanupStage) -> String {
    format!("stale_reap_cleanup_failed:{execution_id}:{}", stage.as_str())
}

/// Deterministic unique key for an expired wait generation.
pub fn wait_expired_event_key(execution_id: &str, generation: u64) -> String {
    format!("wait_expired:{execution_id}:gen:{generation}")
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct DeclareDurableWaitInput {
    pub execution_id: String,
    pub proposal_id: Option<String>,
    pub reason: String,
    pub waiting_on: Option<String>,
    pub declared_at_epoch: i64,
    pub expires_at_epoch: i64,
    pub granted_secs: u64,
    pub declared_after_seq: Option<u64>,
}

/// Result of persisting a new durable wait declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedDurableWait {
    pub wait_id: String,
    pub generation: u64,
    /// If a prior active wait had already passed its deadline before this
    /// renewal arrived, it was atomically transitioned to `expired` and its id
    /// is returned here.
    pub superseded_expired_wait_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DurableWaitRow {
    pub id: String,
    pub execution_id: String,
    pub generation: u64,
    pub proposal_id: Option<String>,
    pub reason: String,
    pub waiting_on: Option<String>,
    pub declared_at: i64,
    pub expires_at: i64,
    pub granted_secs: u64,
    pub declared_after_seq: Option<u64>,
    pub state: DurableWaitState,
    pub superseded_by_generation: Option<u64>,
    pub ended_at: Option<i64>,
    pub observed_expired_at: Option<i64>,
    pub end_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionGuardrailEvent {
    pub id: String,
    pub event_key: String,
    pub execution_id: String,
    pub event_kind: ExecutionGuardrailEventKind,
    pub occurred_at: i64,
    pub observed_at: i64,
    pub wait_id: Option<String>,
    pub wait_generation: Option<u64>,
    pub reap_path: Option<StaleReapPath>,
    pub cleanup_stage: Option<StaleReapCleanupStage>,
    pub detail: Option<String>,
    pub details_json: Option<String>,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct StaleReapGuardrailInput {
    pub reap_path: StaleReapPath,
    pub occurred_at: i64,
    pub observed_at: i64,
    pub threshold_secs: i64,
    pub last_progress_at: Option<String>,
    pub session_name: Option<String>,
    pub slot_id: Option<u8>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct StaleReapCleanupFailureInput {
    pub execution_id: String,
    pub reap_path: StaleReapPath,
    pub stage: StaleReapCleanupStage,
    pub observed_at: i64,
    pub detail: String,
    pub details_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitExpiryTransition {
    Expired { event_id: String },
    AlreadySettled,
    NotYetDue,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaitSettleOutcome {
    pub cancelled: usize,
    pub expired: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuardrailWaitReconcileOutcome {
    pub expired_waits: usize,
    pub cancelled_terminal_waits: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutionGuardrailSummary {
    pub stale_reap_events: u64,
    pub stale_reap_executions: u64,
    pub stale_reap_cleanup_failure_events: u64,
    pub wait_expired_events: u64,
    pub wait_expired_executions: u64,
}

pub(super) const WAIT_ROW_COLUMNS: &str = "id, execution_id, generation, proposal_id, reason, waiting_on, \
    declared_at, expires_at, granted_secs, declared_after_seq, state, \
    superseded_by_generation, ended_at, observed_expired_at, end_reason";

pub(super) fn map_wait_row(row: &Row<'_>) -> rusqlite::Result<DurableWaitRow> {
    let state_raw: String = row.get(10)?;
    let state = state_raw.parse::<DurableWaitState>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let generation_i64: i64 = row.get(2)?;
    let granted_i64: i64 = row.get(8)?;
    let declared_after_seq: Option<i64> = row.get(9)?;
    let superseded_by: Option<i64> = row.get(11)?;
    Ok(DurableWaitRow {
        id: row.get(0)?,
        execution_id: row.get(1)?,
        generation: u64::try_from(generation_i64).unwrap_or(0),
        proposal_id: row.get(3)?,
        reason: row.get(4)?,
        waiting_on: row.get(5)?,
        declared_at: row.get(6)?,
        expires_at: row.get(7)?,
        granted_secs: u64::try_from(granted_i64).unwrap_or(0),
        declared_after_seq: declared_after_seq.and_then(|v| u64::try_from(v).ok()),
        state,
        superseded_by_generation: superseded_by.and_then(|v| u64::try_from(v).ok()),
        ended_at: row.get(12)?,
        observed_expired_at: row.get(13)?,
        end_reason: row.get(14)?,
    })
}

fn map_guardrail_event_row(row: &Row<'_>) -> rusqlite::Result<ExecutionGuardrailEvent> {
    let kind_raw: String = row.get(3)?;
    let event_kind = kind_raw.parse::<ExecutionGuardrailEventKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::from(err.to_string()))
    })?;
    let wait_gen: Option<i64> = row.get(7)?;
    let reap_path_raw: Option<String> = row.get(8)?;
    let reap_path = match reap_path_raw {
        Some(raw) => Some(raw.parse::<StaleReapPath>().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::from(err.to_string()))
        })?),
        None => None,
    };
    let cleanup_stage_raw: Option<String> = row.get(9)?;
    let cleanup_stage = match cleanup_stage_raw {
        Some(raw) => Some(raw.parse::<StaleReapCleanupStage>().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::from(err.to_string()))
        })?),
        None => None,
    };
    Ok(ExecutionGuardrailEvent {
        id: row.get(0)?,
        event_key: row.get(1)?,
        execution_id: row.get(2)?,
        event_kind,
        occurred_at: row.get(4)?,
        observed_at: row.get(5)?,
        wait_id: row.get(6)?,
        wait_generation: wait_gen.and_then(|v| u64::try_from(v).ok()),
        reap_path,
        cleanup_stage,
        detail: row.get(10)?,
        details_json: row.get(11)?,
    })
}

fn expire_wait_row_in_tx(conn: &Connection, wait: &DurableWaitRow, observed_at: i64) -> Result<Option<String>> {
    let updated = conn.execute(
        "UPDATE execution_declared_waits
         SET state = 'expired',
             ended_at = ?2,
             observed_expired_at = ?2,
             end_reason = 'expired'
         WHERE id = ?1
           AND state = 'active'",
        params![wait.id, observed_at],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    let event_id = next_id("grdev");
    let event_key = wait_expired_event_key(&wait.execution_id, wait.generation);
    let wait_gen_i64 = i64::try_from(wait.generation).context("wait generation overflow")?;
    let details_json = serde_json::json!({
        "proposal_id": wait.proposal_id,
        "waiting_on": wait.waiting_on,
        "declared_at": wait.declared_at,
        "expires_at": wait.expires_at,
        "granted_secs": wait.granted_secs,
    })
    .to_string();
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO execution_guardrail_events (
            id, event_key, execution_id, event_kind, occurred_at, observed_at,
            wait_id, wait_generation, detail, details_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            event_id,
            event_key,
            wait.execution_id,
            ExecutionGuardrailEventKind::WaitExpired.as_str(),
            wait.expires_at,
            observed_at,
            wait.id,
            wait_gen_i64,
            wait.reason,
            details_json,
        ],
    )?;
    Ok((inserted > 0).then_some(event_id))
}

fn cancel_wait_row_in_tx(conn: &Connection, wait_id: &str, ended_at: i64, end_reason: &str) -> Result<bool> {
    let updated = conn.execute(
        "UPDATE execution_declared_waits
         SET state = 'cancelled',
             ended_at = ?2,
             end_reason = ?3
         WHERE id = ?1
           AND state = 'active'",
        params![wait_id, ended_at, end_reason],
    )?;
    Ok(updated > 0)
}

fn active_waits_for_execution_in_tx(conn: &Connection, execution_id: &str) -> Result<Vec<DurableWaitRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {WAIT_ROW_COLUMNS}
         FROM execution_declared_waits
         WHERE execution_id = ?1
           AND state = 'active'
         ORDER BY generation ASC"
    ))?;
    let rows = stmt.query_map(params![execution_id], map_wait_row)?;
    collect_rows(rows)
}

fn settle_active_waits_in_tx(
    conn: &Connection,
    execution_id: &str,
    effective_at: i64,
    observed_at: i64,
    cancel_reason: &str,
) -> Result<WaitSettleOutcome> {
    let active = active_waits_for_execution_in_tx(conn, execution_id)?;
    let mut outcome = WaitSettleOutcome::default();
    for wait in active {
        if wait.expires_at > effective_at {
            if cancel_wait_row_in_tx(conn, &wait.id, effective_at, cancel_reason)? {
                outcome.cancelled += 1;
            }
        } else if expire_wait_row_in_tx(conn, &wait, observed_at)?.is_some() {
            outcome.expired += 1;
        }
    }
    Ok(outcome)
}

/// Atomically settle any active declared waits for an execution that just
/// transitioned to a terminal status inside the caller's write transaction.
///
/// Waits whose deadline had not yet arrived when the execution ended are
/// marked `cancelled` and never emit `wait_expired`. Waits whose deadline had
/// already passed before termination are marked `expired` with their original
/// deadline preserved in `occurred_at`.
pub(crate) fn settle_active_waits_for_terminal_execution(
    conn: &Connection,
    execution: &WorkExecution,
) -> Result<WaitSettleOutcome> {
    if !execution.status.is_terminal() {
        return Ok(WaitSettleOutcome::default());
    }
    let observed_at = boss_engine_utils::epoch_time::now_epoch_secs();
    let effective_at = execution.finished_epoch().unwrap_or(observed_at);
    let cancel_reason = format!("execution_{}", execution.status.as_str());
    settle_active_waits_in_tx(conn, &execution.id, effective_at, observed_at, &cancel_reason)
}

/// Insert the unique `stale_reap` guardrail event inside the same transaction
/// that transitions `work_executions.status` to `orphaned`.
pub(crate) fn insert_stale_reap_event_in_tx(
    conn: &Connection,
    execution_id: &str,
    input: &StaleReapGuardrailInput,
) -> Result<bool> {
    let event_id = next_id("grdev");
    let event_key = stale_reap_event_key(execution_id);
    let details_json = serde_json::json!({
        "reap_path": input.reap_path.as_str(),
        "threshold_secs": input.threshold_secs,
        "last_progress_at": input.last_progress_at,
        "session_name": input.session_name,
        "slot_id": input.slot_id,
    })
    .to_string();
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO execution_guardrail_events (
            id, event_key, execution_id, event_kind, occurred_at, observed_at,
            reap_path, detail, details_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            event_id,
            event_key,
            execution_id,
            ExecutionGuardrailEventKind::StaleReap.as_str(),
            input.occurred_at,
            input.observed_at,
            input.reap_path.as_str(),
            input.detail,
            details_json,
        ],
    )?;
    Ok(inserted > 0)
}

pub(crate) fn record_declared_wait_in_tx(
    tx: &Connection,
    input: DeclareDurableWaitInput,
) -> Result<RecordedDurableWait> {
    anyhow::ensure!(input.granted_secs > 0, "declared wait granted_secs must be positive");
    let max_gen: i64 = tx.query_row(
        "SELECT COALESCE(MAX(generation), 0)
             FROM execution_declared_waits
             WHERE execution_id = ?1",
        params![input.execution_id],
        |row| row.get(0),
    )?;
    let next_gen = u64::try_from(max_gen).unwrap_or(0).saturating_add(1);
    let next_gen_i64 = i64::try_from(next_gen).context("wait generation overflow")?;

    let existing_active = active_waits_for_execution_in_tx(tx, &input.execution_id)?;
    let mut superseded_expired_wait_id = None;
    for prior in existing_active {
        if prior.expires_at > input.declared_at_epoch {
            tx.execute(
                "UPDATE execution_declared_waits
                     SET state = 'renewed',
                         superseded_by_generation = ?2,
                         ended_at = ?3,
                         end_reason = 'renewed'
                     WHERE id = ?1
                       AND state = 'active'",
                params![prior.id, next_gen_i64, input.declared_at_epoch],
            )?;
        } else if expire_wait_row_in_tx(tx, &prior, input.declared_at_epoch)?.is_some() {
            superseded_expired_wait_id = Some(prior.id);
        }
    }

    let wait_id = next_id("wait");
    let granted_i64 = i64::try_from(input.granted_secs).context("granted_secs overflow")?;
    let declared_after_seq_i64 = input
        .declared_after_seq
        .map(|seq| i64::try_from(seq).context("declared_after_seq overflow"))
        .transpose()?;
    tx.execute(
        "INSERT INTO execution_declared_waits (
                id, execution_id, generation, proposal_id, reason, waiting_on,
                declared_at, expires_at, granted_secs, declared_after_seq, state
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'active')",
        params![
            wait_id,
            input.execution_id,
            next_gen_i64,
            input.proposal_id,
            input.reason,
            input.waiting_on,
            input.declared_at_epoch,
            input.expires_at_epoch,
            granted_i64,
            declared_after_seq_i64,
        ],
    )?;
    Ok(RecordedDurableWait {
        wait_id,
        generation: next_gen,
        superseded_expired_wait_id,
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// One bulk read for an execution cohort. Event time is the durable
    /// occurrence time; observation time prevents later discoveries from
    /// appearing in an earlier readout. No error text or status inference.
    pub fn execution_guardrail_counts(
        &self,
        execution_ids: &[String],
        as_of: i64,
    ) -> Result<std::collections::HashMap<String, boss_protocol::ExecutionGuardrailCounts>> {
        if execution_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let has_rows: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM execution_guardrail_events LIMIT 1)
                OR EXISTS (SELECT 1 FROM execution_declared_waits LIMIT 1)",
            [],
            |row| row.get(0),
        )?;
        if !has_rows {
            tx.commit()?;
            return Ok(std::collections::HashMap::new());
        }
        let mut counts = std::collections::HashMap::new();
        let ids = id_array(execution_ids);
        {
            let mut stmt = tx.prepare(
                "SELECT execution_id,
                        SUM(event_kind = 'stale_reap'),
                        SUM(event_kind = 'wait_expired'),
                        SUM(event_kind = 'stale_reap_cleanup_failed')
                 FROM execution_guardrail_events
                 WHERE execution_id IN (SELECT value FROM json_each(?1))
                   AND occurred_at <= ?2 AND observed_at <= ?2
                 GROUP BY execution_id",
            )?;
            let rows = stmt.query_map(params![ids, as_of], |row| {
                let stale_reaps: u64 = row.get(1)?;
                let waits_expired: u64 = row.get(2)?;
                Ok((
                    row.get::<_, String>(0)?,
                    boss_protocol::ExecutionGuardrailCounts {
                        stale_reaps,
                        waits_expired,
                        cleanup_failures: row.get(3)?,
                        executions_reaped: u64::from(stale_reaps > 0),
                        executions_wait_expired: u64::from(waits_expired > 0),
                        ..Default::default()
                    },
                ))
            })?;
            for row in rows {
                let (id, count) = row?;
                counts.insert(id, count);
            }
        }
        {
            let mut stmt = tx.prepare(
                "SELECT execution_id, COUNT(*) FROM execution_declared_waits
                 WHERE execution_id IN (SELECT value FROM json_each(?1)) AND declared_at <= ?2
                 GROUP BY execution_id",
            )?;
            let rows = stmt.query_map(params![ids, as_of], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
            })?;
            for row in rows {
                let (id, declared) = row?;
                counts.entry(id).or_default().waits_declared = declared;
            }
        }
        tx.commit()?;
        Ok(counts)
    }

    /// Unix epoch seconds when guardrail instrumentation was installed on this
    /// database, or `None` if absent.
    pub fn execution_guardrails_since(&self) -> Result<Option<i64>> {
        let conn = self.connect()?;
        read_metadata_epoch(&conn, EXECUTION_GUARDRAILS_SINCE_METADATA_KEY)
    }

    /// Persist a new worker-declared wait with a durable id and monotonic
    /// per-execution generation.
    ///
    /// Any prior `active` wait on the same execution is settled atomically in
    /// the same transaction:
    /// - if its deadline is strictly after `declared_at_epoch`, it transitions
    ///   to `renewed` with `superseded_by_generation = new_generation` and
    ///   emits no expiry event;
    /// - if its deadline was already reached (`expires_at <= declared_at_epoch`),
    ///   it transitions to `expired` and emits its `wait_expired` event with
    ///   `occurred_at = old.expires_at` and `observed_at = declared_at_epoch`.
    pub fn record_declared_wait(&self, input: DeclareDurableWaitInput) -> Result<RecordedDurableWait> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(proposal_id) = input.proposal_id.as_deref() {
            let existing = tx
                .query_row(
                    "SELECT id, generation FROM execution_declared_waits WHERE execution_id = ?1 AND proposal_id = ?2",
                    params![input.execution_id, proposal_id],
                    |row| {
                        Ok(RecordedDurableWait {
                            wait_id: row.get(0)?,
                            generation: row.get(1)?,
                            superseded_expired_wait_id: None,
                        })
                    },
                )
                .optional()?;
            if let Some(existing) = existing {
                return Ok(existing);
            }
        }
        let recorded = record_declared_wait_in_tx(&tx, input)?;
        tx.commit()?;
        Ok(recorded)
    }

    /// Update protection shared by live wait holders without creating a new generation.
    pub fn update_declared_wait_deadline(&self, wait_id: &str, deadline: i64, granted_secs: u64) -> Result<()> {
        self.connect()?.execute(
            "UPDATE execution_declared_waits SET expires_at = ?2, granted_secs = ?3 WHERE id = ?1 AND state = 'active'",
            params![wait_id, deadline, granted_secs],
        )?;
        Ok(())
    }

    /// Atomically transition one durable wait from `active` to `expired` if its
    /// deadline has been reached at `observed_at` and its execution did not
    /// already terminate before the deadline. Idempotent across repeated polls
    /// and restarts.
    pub fn record_wait_expired_by_id(&self, wait_id: &str, observed_at: i64) -> Result<WaitExpiryTransition> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<DurableWaitRow> = tx
            .query_row(
                &format!(
                    "SELECT {WAIT_ROW_COLUMNS}
                     FROM execution_declared_waits
                     WHERE id = ?1"
                ),
                params![wait_id],
                map_wait_row,
            )
            .optional()?;
        let Some(wait) = row else {
            return Ok(WaitExpiryTransition::AlreadySettled);
        };
        if wait.state != DurableWaitState::Active {
            return Ok(WaitExpiryTransition::AlreadySettled);
        }
        if wait.expires_at > observed_at {
            return Ok(WaitExpiryTransition::NotYetDue);
        }
        if let Some(execution) = query_execution(&tx, &wait.execution_id)?
            && execution.status.is_terminal()
        {
            let effective_at = execution.finished_epoch().unwrap_or(observed_at);
            if wait.expires_at > effective_at {
                let reason = format!("execution_{}", execution.status.as_str());
                let _ = cancel_wait_row_in_tx(&tx, &wait.id, effective_at, &reason)?;
                tx.commit()?;
                return Ok(WaitExpiryTransition::AlreadySettled);
            }
        }
        let outcome = match expire_wait_row_in_tx(&tx, &wait, observed_at)? {
            Some(event_id) => WaitExpiryTransition::Expired { event_id },
            None => WaitExpiryTransition::AlreadySettled,
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Settle any `active` durable waits for `execution_id` at `at_epoch`:
    /// unexpired waits are cancelled (no expiry event), while already-overdue
    /// waits are transitioned to `expired` with `occurred_at = expires_at` and
    /// `observed_at = at_epoch`.
    pub fn settle_active_waits_for_execution(
        &self,
        execution_id: &str,
        at_epoch: i64,
        cancel_reason: &str,
    ) -> Result<WaitSettleOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = settle_active_waits_in_tx(&tx, execution_id, at_epoch, at_epoch, cancel_reason)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Reconcile all durable `active` waits whose deadline has passed at
    /// `now_epoch_secs` or whose owning execution is already terminal.
    ///
    /// Safe to run on startup after a restart and periodically: atomic state
    /// transitions plus unique event keys guarantee each overdue wait produces
    /// at most one `wait_expired` event.
    pub fn reconcile_durable_waits(&self, now_epoch_secs: i64) -> Result<GuardrailWaitReconcileOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidates: Vec<(DurableWaitRow, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT w.id, w.execution_id, w.generation, w.proposal_id, w.reason, w.waiting_on,
                        w.declared_at, w.expires_at, w.granted_secs, w.declared_after_seq, w.state,
                        w.superseded_by_generation, w.ended_at, w.observed_expired_at, w.end_reason,
                        e.status, e.finished_at
                 FROM execution_declared_waits w
                 JOIN work_executions e ON e.id = w.execution_id
                 WHERE w.state = 'active'
                   AND (
                       w.expires_at <= ?1
                       OR e.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                   )
                 ORDER BY w.expires_at ASC, w.id ASC",
            )?;
            let rows = stmt.query_map(params![now_epoch_secs], |row| {
                let wait = map_wait_row(row)?;
                let status: String = row.get(15)?;
                let finished_at: Option<String> = row.get(16)?;
                Ok((wait, status, finished_at))
            })?;
            collect_rows(rows)?
        };

        let mut outcome = GuardrailWaitReconcileOutcome::default();
        for (wait, status_raw, finished_at) in candidates {
            let is_terminal = status_raw
                .parse::<ExecutionStatus>()
                .is_ok_and(|status| status.is_terminal());
            if is_terminal {
                let effective_at = parse_epoch_opt(finished_at.as_deref()).unwrap_or(now_epoch_secs);
                if wait.expires_at > effective_at {
                    let reason = format!("execution_{status_raw}");
                    if cancel_wait_row_in_tx(&tx, &wait.id, effective_at, &reason)? {
                        outcome.cancelled_terminal_waits += 1;
                    }
                } else if expire_wait_row_in_tx(&tx, &wait, now_epoch_secs)?.is_some() {
                    outcome.expired_waits += 1;
                }
            } else if wait.expires_at <= now_epoch_secs && expire_wait_row_in_tx(&tx, &wait, now_epoch_secs)?.is_some()
            {
                outcome.expired_waits += 1;
            }
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Persist a physical cleanup failure separately from the execution's
    /// `stale_reap` event. Returns `true` if a new event row was inserted, or
    /// `false` if this `(execution_id, stage)` failure was already recorded.
    pub fn record_stale_reap_cleanup_failure(&self, input: StaleReapCleanupFailureInput) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event_id = next_id("grdev");
        let event_key = stale_reap_cleanup_failed_event_key(&input.execution_id, input.stage);
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO execution_guardrail_events (
                id, event_key, execution_id, event_kind, occurred_at, observed_at,
                reap_path, cleanup_stage, detail, details_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                event_id,
                event_key,
                input.execution_id,
                ExecutionGuardrailEventKind::StaleReapCleanupFailed.as_str(),
                input.observed_at,
                input.observed_at,
                input.reap_path.as_str(),
                input.stage.as_str(),
                input.detail,
                input.details_json,
            ],
        )?;
        tx.commit()?;
        Ok(inserted > 0)
    }

    /// List all durable waits recorded for `execution_id` in generation order.
    pub fn list_durable_waits_for_execution(&self, execution_id: &str) -> Result<Vec<DurableWaitRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {WAIT_ROW_COLUMNS}
             FROM execution_declared_waits
             WHERE execution_id = ?1
             ORDER BY generation ASC"
        ))?;
        let rows = stmt.query_map(params![execution_id], map_wait_row)?;
        collect_rows(rows)
    }

    /// List all guardrail events recorded for `execution_id`, oldest first.
    pub fn list_execution_guardrail_events(&self, execution_id: &str) -> Result<Vec<ExecutionGuardrailEvent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, event_key, execution_id, event_kind, occurred_at, observed_at,
                    wait_id, wait_generation, reap_path, cleanup_stage, detail, details_json
             FROM execution_guardrail_events
             WHERE execution_id = ?1
             ORDER BY occurred_at ASC, observed_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![execution_id], map_guardrail_event_row)?;
        collect_rows(rows)
    }

    /// Aggregate guardrail event counts and distinct affected-execution counts
    /// for a selected set of execution ids.
    pub fn summarize_guardrail_events_for_executions(
        &self,
        execution_ids: &[String],
    ) -> Result<ExecutionGuardrailSummary> {
        if execution_ids.is_empty() {
            return Ok(ExecutionGuardrailSummary::default());
        }
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT event_kind, COUNT(*), COUNT(DISTINCT execution_id)
             FROM execution_guardrail_events
             WHERE execution_id IN (SELECT value FROM json_each(?1))
             GROUP BY event_kind",
        )?;
        let mut summary = ExecutionGuardrailSummary::default();
        let rows = stmt.query_map([id_array(execution_ids)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (kind_raw, event_count, exec_count) = row?;
            let events = u64::try_from(event_count).unwrap_or(0);
            let execs = u64::try_from(exec_count).unwrap_or(0);
            match kind_raw.parse::<ExecutionGuardrailEventKind>()? {
                ExecutionGuardrailEventKind::StaleReap => {
                    summary.stale_reap_events = events;
                    summary.stale_reap_executions = execs;
                }
                ExecutionGuardrailEventKind::StaleReapCleanupFailed => {
                    summary.stale_reap_cleanup_failure_events = events;
                }
                ExecutionGuardrailEventKind::WaitExpired => {
                    summary.wait_expired_events = events;
                    summary.wait_expired_executions = execs;
                }
            }
        }
        Ok(summary)
    }
}
