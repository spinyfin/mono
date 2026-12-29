//! Durable creation-time provenance storage, kill-switch plumbing, and
//! board-change invalidation triggers for [`boss_protocol::WorkProvenance`].
//!
//! Projection assembly lives in [`crate::work_provenance_assembler`].

use boss_protocol::Task;
use rusqlite::{Connection, OptionalExtension, params};

use crate::schema_init::table_exists;
use crate::{Result, WorkDb};

/// UTC migration id for `work_item_creation_provenance` and its indexes/triggers.
pub(crate) const MIGRATION_ID: &str = "20261214_2000_work_item_creation_provenance";

/// Metadata key mirroring the `work_item_provenance` runtime kill switch.
pub(crate) const WORK_ITEM_PROVENANCE_METADATA_KEY: &str = "work_item_provenance";

/// Optional structured origin fields captured at task creation time alongside
/// the immutable `creator_actor` and `created_via`.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CreationProvenance {
    /// Resolved by the engine from transport identity, never from input.author.
    #[builder(default)]
    pub instruction_author: crate::design_instructions::InstructionAuthor,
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

/// Whether `work_item_provenance` is currently enabled. Defaults to `true`
/// when the metadata key is absent (matching the default-on kill switch).
pub(crate) fn is_enabled(conn: &Connection) -> Result<bool> {
    if !table_exists(conn, "metadata")? {
        return Ok(true);
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [WORK_ITEM_PROVENANCE_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(raw.as_deref().map(str::trim), Some("false" | "0" | "off")))
}

pub(crate) fn to_rusqlite_error(err: anyhow::Error) -> rusqlite::Error {
    err.downcast::<rusqlite::Error>()
        .unwrap_or_else(|err| rusqlite::Error::ToSqlConversionFailure(err.into()))
}

impl WorkDb {
    /// Mirror the `work_item_provenance` runtime kill switch into `metadata`
    /// so transactional readers and writers see live toggles without restart.
    pub fn set_work_item_provenance_enabled(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                WORK_ITEM_PROVENANCE_METADATA_KEY,
                if enabled { "true" } else { "false" }
            ],
        )?;
        Ok(())
    }

    /// Read the mirrored `work_item_provenance` kill switch state.
    pub fn work_item_provenance_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        is_enabled(&conn)
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_item_creation_provenance (
             work_item_id              TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE ON UPDATE CASCADE,
             creator_actor             TEXT NOT NULL,
             created_via               TEXT NOT NULL,
             source_kind               TEXT,
             source_work_item_id       TEXT,
             source_execution_id       TEXT,
             source_pr_url             TEXT,
             source_pr_number          INTEGER,
             gatekeeper_event_id       TEXT,
             handled_work_item_id      TEXT,
             coordinator_session_id    TEXT,
             coordinator_generation_id TEXT,
             coordinator_message_id    TEXT,
             coordinator_sent_at       TEXT,
             coordinator_transport     TEXT,
             reason                    TEXT,
             recorded_at               TEXT NOT NULL
         );",
    )?;
    if table_exists(conn, "gatekeeper_actions")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_gatekeeper_actions_target_id
                 ON gatekeeper_actions (target_id, action_kind);",
        )?;
    }
    for (table, column) in [
        ("pr_review_batches", "final_verdict_proposal_id"),
        ("pr_review_verdicts", "revision_task_id"),
        ("followup_materializations", "task_id"),
    ] {
        if table_exists(conn, table)? {
            conn.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS idx_{table}_provenance_{column} ON {table} ({column});"
            ))?;
        }
    }
    if table_exists(conn, "task_status_audit")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_task_status_audit_creation_provenance
             ON task_status_audit (work_item_id, property, old_value, age_is_lower_bound, basis, id, actor)
             WHERE property = 'status' AND old_value IS NULL
               AND age_is_lower_bound = 0 AND basis != 'unknown_legacy';",
        )?;
    }
    crate::board_projection_schema::refine_triggers(conn)
}

/// Board-change invalidation triggers for provenance tables. Named
/// `board_changes_*` so `board_projection_schema::refine_triggers` recreates
/// them alongside the rest of the board journal.
pub(super) fn install_journal_triggers(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "board_changes")? {
        return Ok(());
    }
    if table_exists(conn, "work_item_creation_provenance")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_work_item_creation_provenance_INSERT
             AFTER INSERT ON work_item_creation_provenance BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'work_item_creation_provenance' WHERE NEW.work_item_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_work_item_creation_provenance_UPDATE
             AFTER UPDATE ON work_item_creation_provenance BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'work_item_creation_provenance' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_work_item_creation_provenance_DELETE
             AFTER DELETE ON work_item_creation_provenance BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'work_item_creation_provenance' WHERE OLD.work_item_id IS NOT NULL;
             END;",
        )?;
    }
    if table_exists(conn, "gatekeeper_actions")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_gatekeeper_actions_provenance_INSERT
             AFTER INSERT ON gatekeeper_actions
             WHEN NEW.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')
             BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.target_id, 'gatekeeper_actions' WHERE NEW.target_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_gatekeeper_actions_provenance_DELETE
             AFTER DELETE ON gatekeeper_actions
             WHEN OLD.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')
             BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.target_id, 'gatekeeper_actions' WHERE OLD.target_id IS NOT NULL;
             END;",
        )?;
    }
    if table_exists(conn, "gatekeeper_events")? {
        // Event IDs are provenance dependencies just like work-item IDs.
        // Retained DigestEvent sources let updates and deletes invalidate only
        // the cards that read this event, without a broad board rebuild.
        for (operation, ids) in [
            ("INSERT", "SELECT NEW.id AS id"),
            ("UPDATE", "SELECT OLD.id AS id UNION SELECT NEW.id"),
            ("DELETE", "SELECT OLD.id AS id"),
        ] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS board_changes_gatekeeper_events_provenance_{operation}
                 AFTER {operation} ON gatekeeper_events BEGIN
                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM ({ids});
                 END;"
            ))?;
        }
    }
    if table_exists(conn, "automations")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_automations_provenance_UPDATE
             AFTER UPDATE OF name ON automations BEGIN
             INSERT INTO board_changes(source) VALUES ('automations');
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_automations_provenance_DELETE
             AFTER DELETE ON automations BEGIN
             INSERT INTO board_changes(source) VALUES ('automations');
             END;",
        )?;
    }
    Ok(())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Persist immutable creation-time provenance inside the creator's transaction.
/// Respects the `work_item_provenance` kill switch.
pub(crate) fn record_creation_provenance_in_tx(
    conn: &Connection,
    work_item_id: &str,
    creator_actor: &str,
    created_via: &str,
    recorded_at: &str,
    extra: Option<&CreationProvenance>,
) -> rusqlite::Result<()> {
    crate::design_instructions::capture_work_item(
        conn,
        work_item_id,
        extra.map(|e| e.instruction_author).unwrap_or_default(),
        recorded_at,
    )
    .map_err(to_rusqlite_error)?;
    crate::design_instructions::retain_pr_reference(conn, work_item_id, created_via).map_err(to_rusqlite_error)?;
    if !table_exists(conn, "work_item_creation_provenance").map_err(to_rusqlite_error)? {
        return Ok(());
    }
    if !is_enabled(conn).map_err(to_rusqlite_error)? {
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
