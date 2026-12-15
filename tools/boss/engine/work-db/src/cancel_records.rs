//! The durable record of who cancelled an execution and why.
//!
//! Every path that terminalizes an execution as `cancelled` calls
//! [`stage_cancel_provenance`] inside its transaction. That writes one row to
//! `execution_cancel_events`, so the record commits or rolls back with the
//! cancel itself, and stages an [`Event::ExecutionCancelled`] notification
//! that is published only after the commit.
//!
//! This crate cannot reach `engine-audit.log` or the dispatch timeline: both
//! live above it. The engine's publisher (`boss_engine::cancel_timeline`)
//! reads the undelivered rows through [`WorkDb::pending_cancel_records`],
//! writes the audit record and, for a cancel whose caller did not put it on
//! the timeline itself, the `execution_cancelled` dispatch event, then calls
//! [`WorkDb::acknowledge_cancel_record`]. A row is delivered at least once: a
//! crash between the write and the acknowledgement repeats it, carrying the
//! original [`ExecutionCancelRecord::cancelled_at`].

use serde::{Deserialize, Serialize};

use super::*;

/// Migration id for the `execution_cancel_events` table.
pub(super) const MIGRATION_ID: &str = "20261118_1530_execution_cancel_events";

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS execution_cancel_events (
    execution_id TEXT PRIMARY KEY NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
    event_json TEXT NOT NULL,
    delivered INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS execution_cancel_events_pending_idx
ON execution_cancel_events(execution_id) WHERE delivered = 0";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

/// One committed cancel, as stored in `execution_cancel_events.event_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionCancelRecord {
    pub execution_id: String,
    pub work_item_id: String,
    /// The status that was terminalized (the row says `cancelled` afterwards).
    pub from_status: String,
    /// Who decided the cancel, in the `tasks.last_status_actor` vocabulary.
    pub actor: String,
    pub reason: String,
    /// Whether the cancel also moved the owning row (demoted it from Doing
    /// and/or stopped it in Backlog).
    pub work_item_moved: bool,
    pub queued_only: bool,
    /// Pid of the process that issued the cancel, when it arrived over RPC.
    pub peer_pid: Option<i32>,
    /// Epoch seconds at which the cancel was written.
    pub cancelled_at: String,
}

/// Everything one cancel records. Built by every path that terminalizes an
/// execution as `cancelled` and handed to [`stage_cancel_provenance`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct CancelProvenance<'a> {
    pub execution_id: &'a str,
    pub work_item_id: &'a str,
    pub from_status: ExecutionStatus,
    pub actor: StatusActor,
    pub reason: &'a str,
    pub work_item_moved: bool,
    pub queued_only: bool,
    pub peer_pid: Option<i32>,
}

/// Record one cancel in the cancelling transaction `tx`, and stage the
/// notification that wakes the publisher once that transaction commits. One
/// funnel keeps the vocabulary identical across every cancel path: who
/// (`actor`), why (`reason`), the status that was terminalized
/// (`from_status`), and whether the cancel also moved the owning row
/// (`work_item_moved`).
pub(crate) fn stage_cancel_provenance(
    tx: &Connection,
    pending: &mut PendingEvents,
    cancel: CancelProvenance<'_>,
) -> Result<()> {
    let record = ExecutionCancelRecord {
        execution_id: cancel.execution_id.to_owned(),
        work_item_id: cancel.work_item_id.to_owned(),
        from_status: cancel.from_status.as_str().to_owned(),
        actor: cancel.actor.as_str().to_owned(),
        reason: cancel.reason.to_owned(),
        work_item_moved: cancel.work_item_moved,
        queued_only: cancel.queued_only,
        peer_pid: cancel.peer_pid,
        cancelled_at: now_string(),
    };
    // An execution is cancelled once; REPLACE only matters for a row that was
    // put back by hand and cancelled again, where the later cancel stands.
    tx.execute(
        "INSERT OR REPLACE INTO execution_cancel_events (execution_id, event_json, delivered) VALUES (?1, ?2, 0)",
        params![record.execution_id, serde_json::to_string(&record)?],
    )?;
    pending.push(Event::ExecutionCancelled {
        execution_id: record.execution_id,
        task_id: record.work_item_id,
    });
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Committed cancels the publisher has not yet written to the audit log
    /// and dispatch timeline, oldest execution id first.
    pub fn pending_cancel_records(&self) -> Result<Vec<ExecutionCancelRecord>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT event_json FROM execution_cancel_events WHERE delivered = 0 ORDER BY execution_id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Mark `execution_id`'s cancel record as published.
    pub fn acknowledge_cancel_record(&self, execution_id: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE execution_cancel_events SET delivered = 1 WHERE execution_id = ?1",
            [execution_id],
        )?;
        Ok(())
    }
}

/// Options for [`WorkDb::cancel_execution_with`].
///
/// Defaults match the historical `cancel_execution` contract: any
/// non-terminal row may be cancelled, with reason `"explicit cancel"`.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CancelExecutionOpts {
    /// Caller-supplied reason written into the
    /// terminalization log line (and, at the RPC layer, the engine
    /// audit trail). Empty/whitespace is treated as unset.
    pub reason: Option<String>,
    /// When true, refuse any execution that is not never-started
    /// (`queued` / `ready` / `waiting_dependency` / `claimed` — see
    /// [`ExecutionStatus::is_pre_run`]). A `claimed` row is still accepted
    /// here: it is in the spawn window but no run has started, and the
    /// requested-host pre-start cancel depends on being able to
    /// terminalize it. Live workers must be stopped via
    /// `bossctl agents stop` instead.
    #[builder(default)]
    pub queued_only: bool,
    /// When true, a never-started cancel with a supplied reason writes that
    /// reason onto `work_executions.last_error`. Opt-in so benign cancels
    /// (parent PR merged, pause-only refusal, `bossctl executions cancel`)
    /// do not stamp a pre-start failure onto a field that `boss task show`
    /// and review-guide reconcile treat as one. Set by requested-host
    /// pre-start failure and host-ineligible cancels.
    #[builder(default)]
    pub record_failure_reason: bool,
    /// When true, the cancel leaves the work item exactly as it was. The
    /// default (`false`) applies the cancel-means-stop contract: when the
    /// cancelled execution is the row's latest and no other non-terminal
    /// execution exists, the row is parked in Backlog (`status = todo`,
    /// `autostart = 0`) with
    /// [`crate::EXECUTION_CANCELLED_DISPATCH_FAILED_REASON`] stamped
    /// so the board shows *why* nothing is queued instead of a phantom
    /// "Queued" card. Opt out only when the caller is about to replace the
    /// execution itself (the merge poller converting a revision, a forced
    /// dispatch cleaning up a row it created) — leaving `autostart = 1`
    /// behind a terminal execution with no successor is the stranded state
    /// `reconcile_work_item_execution` otherwise has to converge later.
    #[builder(default)]
    pub keep_work_item_schedulable: bool,
    /// Who decided the cancel. Written into the park text ("was cancelled
    /// by a human (…)") and the terminalization log line; the app-level
    /// caller also puts it on the execution's dispatch timeline. Defaults to
    /// [`StatusActor::Engine`]: every entry point that does not name an
    /// actor is reached from engine code, and an RPC handler names the
    /// caller it resolved from the peer pid.
    #[builder(default = StatusActor::Engine)]
    pub actor: StatusActor,
    /// Pid of the process that issued the cancel, when it arrived over RPC.
    /// Carried onto the audit record so a cancel traces to its issuer.
    pub peer_pid: Option<i32>,
}

impl Default for CancelExecutionOpts {
    fn default() -> Self {
        Self {
            reason: None,
            queued_only: false,
            record_failure_reason: false,
            keep_work_item_schedulable: false,
            actor: StatusActor::Engine,
            peer_pid: None,
        }
    }
}

/// Prose form of a cancel's actor for the park text ("was cancelled by …").
/// `None` is a cancel that predates provenance, rendered as "not recorded"
/// rather than guessed. Uses the `tasks.last_status_actor` vocabulary
/// ([`StatusActor`]) so dispatch events and the status column read the same.
pub fn describe_cancel_actor(actor: Option<StatusActor>) -> &'static str {
    match actor {
        Some(StatusActor::Human) => "a human",
        Some(StatusActor::BgCoordinator) => "the background coordinator",
        Some(StatusActor::Boss) => "the coordinator",
        Some(StatusActor::Engine) => "the engine",
        Some(StatusActor::Boothby) => "Boothby",
        Some(StatusActor::Progression) => "the progression engine",
        None => "a party the engine did not record",
    }
}

/// What [`WorkDb::cancel_execution_with_outcome`] did.
#[derive(Debug, Clone)]
pub struct CancelledExecution {
    /// The execution row after the cancel (`status = cancelled`).
    pub execution: WorkExecution,
    /// Whether the owning work item was parked on the halt surface
    /// (`park_work_item_after_cancel`): `false` when the caller opted out
    /// with `keep_work_item_schedulable`, when the row was not `todo`, or
    /// when this execution was not the row's governing one.
    pub work_item_parked: bool,
}
