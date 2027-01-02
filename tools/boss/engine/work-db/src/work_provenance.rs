//! Durable creation-time provenance storage for [`boss_protocol::WorkProvenance`].
//!
//! Projection assembly lives in [`crate::work_provenance_assembler`].

use boss_protocol::Task;
use rusqlite::{Connection, params};

use crate::schema_init::table_exists;

/// Optional structured origin fields captured at task creation time alongside
/// the immutable `creator_actor` and `created_via`.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CreationProvenance {
    /// Optional creator actor override when the ledger's coarse write tier
    /// differs from the originating actor (e.g. human batch creates that write
    /// under `"engine"`, or worker peers whose coarse write tier is `"human"`).
    pub creator_actor: Option<String>,
    /// Optional structured sub-kind (`"file_limit_split"`, `"prerequisite"`,
    /// `"boss_bug"`, `"gatekeeper_followup"`, `"gatekeeper_revision"`,
    /// `"coordinator_rpc"`, `"worker"`, etc.).
    pub source_kind: Option<String>,
    pub source_work_item_id: Option<String>,
    pub source_execution_id: Option<String>,
    pub source_pr_url: Option<String>,
    pub source_pr_number: Option<i64>,
    pub gatekeeper_event_id: Option<String>,
    pub handled_work_item_id: Option<String>,
    pub coordinator_session_id: Option<String>,
    pub coordinator_generation_id: Option<String>,
    pub coordinator_message_id: Option<String>,
    pub coordinator_sent_at: Option<String>,
    pub coordinator_transport: Option<String>,
    pub reason: Option<String>,
}

pub(crate) fn to_rusqlite_error(err: anyhow::Error) -> rusqlite::Error {
    err.downcast::<rusqlite::Error>()
        .unwrap_or_else(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Persist immutable creation-time provenance inside the creator's transaction.
pub(crate) fn record_creation_provenance_in_tx(
    conn: &Connection,
    work_item_id: &str,
    creator_actor: &str,
    created_via: &str,
    recorded_at: &str,
    extra: Option<&CreationProvenance>,
) -> rusqlite::Result<()> {
    if !table_exists(conn, "work_item_creation_provenance").map_err(to_rusqlite_error)? {
        return Ok(());
    }
    let effective_creator_actor = extra
        .and_then(|e| non_empty(e.creator_actor.as_deref()))
        .unwrap_or(creator_actor);
    let extra_ref = extra;
    conn.execute(
        "INSERT OR REPLACE INTO work_item_creation_provenance (
             work_item_id, creator_actor, created_via, source_kind,
             source_work_item_id, source_execution_id, source_pr_url, source_pr_number,
             gatekeeper_event_id, handled_work_item_id,
             coordinator_session_id, coordinator_generation_id,
             coordinator_message_id, coordinator_sent_at, coordinator_transport,
             reason, recorded_at
         ) VALUES (
             ?1, ?2, ?3, ?4,
             ?5, ?6, ?7, ?8,
             ?9, ?10,
             ?11, ?12,
             ?13, ?14, ?15,
             ?16, ?17
         )",
        params![
            work_item_id,
            effective_creator_actor,
            created_via,
            extra_ref.and_then(|e| non_empty(e.source_kind.as_deref())),
            extra_ref.and_then(|e| non_empty(e.source_work_item_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.source_execution_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.source_pr_url.as_deref())),
            extra_ref.and_then(|e| e.source_pr_number),
            extra_ref.and_then(|e| non_empty(e.gatekeeper_event_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.handled_work_item_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.coordinator_session_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.coordinator_generation_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.coordinator_message_id.as_deref())),
            extra_ref.and_then(|e| non_empty(e.coordinator_sent_at.as_deref())),
            extra_ref.and_then(|e| non_empty(e.coordinator_transport.as_deref())),
            extra_ref.and_then(|e| non_empty(e.reason.as_deref())),
            recorded_at,
        ],
    )?;
    Ok(())
}

/// Attach structured provenance to a batch of tasks and chores in one pass.
pub(crate) fn attach(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    if let Err(err) = crate::work_provenance_assembler::attach_many(conn, tasks, chores) {
        tracing::warn!(?err, "{caller}: failed to attach work provenance; ignoring");
    }
}

/// Attach structured provenance to a single freshly-created or single-read task.
pub(crate) fn attach_single(conn: &Connection, task: &mut Task, caller: &str) {
    attach(conn, std::slice::from_mut(task), &mut [], caller);
}
