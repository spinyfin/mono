//! Discrete shared coordinator handoff facts, monotonic sequence allocation,
//! consumer cursors, opportunistic 7-day GC, and lossless v1/v2 reconciliation.

use anyhow::{Context, Result, bail};
use boss_engine_storage_values::{
    CarryoverDelta, CoordinatorHandoff, HandoffState, MAX_ACTIVE_SHARED_FACTS, MAX_SHARED_FACT_BODY_BYTES,
    MAX_SHARED_FACTS_BODY_BYTES, SHARED_FACTS_GC_RETENTION_SECS, SHARED_FACTS_SOFT_BYTES, SHARED_FACTS_SOFT_COUNT,
    SHARED_FACTS_V1_SUPERSEDE_INSTANCE, SharedFact, SharedFactCursor, StructuredHandoffDelta,
    StructuredHandoffSnapshot, V1CarryoverState, carryover_write_marker,
};
use boss_protocol::SharedFactKind;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use super::coordinator_handoff_store::{
    HANDOFF_METADATA_KEY, LAST_V2_MIRROR_WRITE_ID_KEY, MAIN_WORKING_NOTES_ARCHIVE_KEY, MAIN_WORKING_NOTES_KEY,
    V1_ARCHIVE_METADATA_KEY, V1_CARRYOVER_METADATA_KEY, V1_CARRYOVER_STATE_KEY, private_reset_notes_metadata_key,
};
use crate::WorkDb;

/// Independent migration id for `coordinator_shared_facts` and `coordinator_fact_cursors`.
pub(crate) const MIGRATION_ID: &str = "20261228_1656_coordinator_shared_facts";

/// Metadata key storing the persistent next monotonic `updated_seq` value.
pub const SHARED_FACTS_NEXT_SEQ_KEY: &str = "coordinator.shared_facts.next_seq";

/// Consumer id recorded in `coordinator_fact_cursors` for the unattended background coordinator.
pub const BG_COORDINATOR_CONSUMER_ID: &str = "bg_coordinator";

const EMPTY_MIRROR_SENTINEL: &str = "empty";
const V1_SUPERSEDE_REASON: &str = "superseded by v1 write while coordinator_structured_handoff was off";
const SOFT_WARNING_OLDEST_LIMIT: usize = 5;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_shared_facts (
            id                      TEXT PRIMARY KEY,
            kind                    TEXT NOT NULL,
            product_id              TEXT REFERENCES products(id) ON DELETE SET NULL,
            body                    TEXT NOT NULL,
            revision                INTEGER NOT NULL DEFAULT 1,
            updated_seq             INTEGER NOT NULL,
            created_at              INTEGER NOT NULL,
            updated_at              INTEGER NOT NULL,
            created_by_instance     TEXT NOT NULL,
            updated_by_instance     TEXT NOT NULL,
            updated_by_spawn_token  TEXT NOT NULL DEFAULT '',
            expires_at              INTEGER,
            removed_at              INTEGER,
            removed_by_instance     TEXT,
            removal_reason          TEXT,
            CHECK (kind IN ('world_fact', 'decision', 'prohibition', 'pending_question', 'reminder')),
            CHECK (kind <> 'reminder' OR expires_at IS NOT NULL)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_coordinator_shared_facts_seq
            ON coordinator_shared_facts(updated_seq);
        CREATE TABLE IF NOT EXISTS coordinator_fact_cursors (
            consumer_id                     TEXT PRIMARY KEY,
            spawn_token                     TEXT NOT NULL,
            last_seen_seq                   INTEGER NOT NULL,
            last_seen_carryover_write_id    TEXT NOT NULL DEFAULT '',
            last_delivered_at               INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

/// Outcome of checking/reconciling `metadata["coordinator.handoff"]` into v2 carry-over state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V1ReconcileOutcome {
    Unchanged,
    Bootstrapped {
        carryover_write_id: String,
    },
    SupersededByV1Write {
        superseded_count: usize,
        new_carryover_write_id: String,
    },
    Unreadable(String),
}

/// Parameters for adding a shared fact row.
#[derive(Debug, Clone, bon::Builder)]
pub struct AddSharedFactInput<'a> {
    pub kind: SharedFactKind,
    pub product_id: Option<&'a str>,
    pub body: &'a str,
    pub writer_instance_id: &'a str,
    pub writer_spawn_token: &'a str,
    pub expires_at: Option<i64>,
    pub now_epoch_secs: i64,
}

/// Parameters for updating an existing shared fact row.
#[derive(Debug, Clone, bon::Builder)]
pub struct UpdateSharedFactInput<'a> {
    pub id: &'a str,
    pub expected_revision: Option<i64>,
    pub body: Option<&'a str>,
    pub expires_at: Option<i64>,
    #[builder(default)]
    pub clear_expiry: bool,
    pub writer_instance_id: &'a str,
    pub writer_spawn_token: &'a str,
    pub now_epoch_secs: i64,
}

/// Parameters for soft-removing an existing shared fact row.
#[derive(Debug, Clone, bon::Builder)]
pub struct RemoveSharedFactInput<'a> {
    pub id: &'a str,
    pub expected_revision: Option<i64>,
    pub reason: Option<&'a str>,
    pub writer_instance_id: &'a str,
    pub writer_spawn_token: &'a str,
    pub now_epoch_secs: i64,
}

/// Named cursor positions for one confirmed structured handoff delivery.
/// Grouping the adjacent sequence and carry-over ids keeps callers from
/// silently swapping them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct StructuredHandoffCursorAdvance<'a> {
    pub spawn_token: &'a str,
    pub baseline_seq: i64,
    pub new_seq: i64,
    pub baseline_carryover_write_id: &'a str,
    pub new_carryover_write_id: &'a str,
    pub delivered_at: i64,
}

/// Result of adding or updating a shared fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedFactWriteOutcome {
    Written {
        fact: SharedFact,
        soft_warning_oldest: Vec<SharedFact>,
        mirror: Option<CoordinatorHandoff>,
        reconcile: V1ReconcileOutcome,
    },
    Conflict {
        fact: Option<SharedFact>,
        reason: String,
        reconcile: V1ReconcileOutcome,
    },
    CapExceeded {
        active_count: usize,
        active_body_bytes: usize,
        max_count: usize,
        max_body_bytes: usize,
        oldest_entries: Vec<SharedFact>,
        reconcile: V1ReconcileOutcome,
    },
}

/// Result of soft-removing a shared fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedFactRemoveOutcome {
    Removed {
        fact: SharedFact,
        prior_body: String,
        mirror: Option<CoordinatorHandoff>,
        reconcile: V1ReconcileOutcome,
    },
    NotFound {
        id: String,
        reconcile: V1ReconcileOutcome,
    },
    Conflict {
        fact: SharedFact,
        reason: String,
        reconcile: V1ReconcileOutcome,
    },
}

/// Result of retiring legacy `v1_carryover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetireLegacyOutcome {
    Retired {
        retired_write_id: String,
        active_fact_count: usize,
        mirror: Option<CoordinatorHandoff>,
        reconcile: V1ReconcileOutcome,
    },
    AlreadyRetired {
        active_fact_count: usize,
        mirror: Option<CoordinatorHandoff>,
        reconcile: V1ReconcileOutcome,
    },
    RefusedEmpty {
        reconcile: V1ReconcileOutcome,
    },
}

fn get_meta(tx: &Transaction<'_>, key: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| row.get(0))
        .optional()?)
}

fn set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn delete_meta(tx: &Transaction<'_>, key: &str) -> Result<()> {
    tx.execute("DELETE FROM metadata WHERE key = ?1", [key])?;
    Ok(())
}

fn map_shared_fact(row: &Row<'_>) -> rusqlite::Result<SharedFact> {
    let kind_raw: String = row.get(1)?;
    let kind = kind_raw.parse::<SharedFactKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(std::io::Error::other(err)))
    })?;
    Ok(SharedFact {
        id: row.get(0)?,
        kind,
        product_id: row.get(2)?,
        body: row.get(3)?,
        revision: row.get(4)?,
        updated_seq: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        created_by_instance: row.get(8)?,
        updated_by_instance: row.get(9)?,
        updated_by_spawn_token: row.get(10)?,
        expires_at: row.get(11)?,
        removed_at: row.get(12)?,
        removed_by_instance: row.get(13)?,
        removal_reason: row.get(14)?,
    })
}

const FACT_SELECT: &str = "SELECT id, kind, product_id, body, revision, updated_seq, created_at, updated_at, \
     created_by_instance, updated_by_instance, updated_by_spawn_token, expires_at, removed_at, \
     removed_by_instance, removal_reason FROM coordinator_shared_facts";

fn current_max_seq_in_tx(tx: &Transaction<'_>) -> Result<i64> {
    let stored_next = get_meta(tx, SHARED_FACTS_NEXT_SEQ_KEY)?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(1);
    let table_max: i64 = tx.query_row(
        "SELECT COALESCE(MAX(updated_seq), 0) FROM coordinator_shared_facts",
        [],
        |row| row.get(0),
    )?;
    Ok(stored_next.saturating_sub(1).max(table_max))
}

fn ensure_next_seq_floor_in_tx(tx: &Transaction<'_>) -> Result<i64> {
    let stored_next = get_meta(tx, SHARED_FACTS_NEXT_SEQ_KEY)?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(1);
    let table_next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(updated_seq) + 1, 1) FROM coordinator_shared_facts",
        [],
        |row| row.get(0),
    )?;
    let next = stored_next.max(table_next).max(1);
    set_meta(tx, SHARED_FACTS_NEXT_SEQ_KEY, &next.to_string())?;
    Ok(next)
}

fn allocate_next_seq_in_tx(tx: &Transaction<'_>) -> Result<i64> {
    let seq = ensure_next_seq_floor_in_tx(tx)?;
    set_meta(tx, SHARED_FACTS_NEXT_SEQ_KEY, &(seq.saturating_add(1)).to_string())?;
    Ok(seq)
}

fn gc_shared_facts_in_tx(tx: &Transaction<'_>, now_epoch_secs: i64) -> Result<usize> {
    // Persist the monotonic sequence floor before deleting rows so removing the
    // highest-updated_seq row can never cause sequence reuse.
    ensure_next_seq_floor_in_tx(tx)?;
    let cutoff = now_epoch_secs.saturating_sub(SHARED_FACTS_GC_RETENTION_SECS);
    let deleted = tx.execute(
        "DELETE FROM coordinator_shared_facts
         WHERE (removed_at IS NOT NULL AND removed_at <= ?1)
            OR (expires_at IS NOT NULL AND expires_at <= ?1)",
        [cutoff],
    )?;
    Ok(deleted)
}

fn list_active_facts_in_tx(tx: &Transaction<'_>, now_epoch_secs: i64) -> Result<Vec<SharedFact>> {
    let mut stmt = tx.prepare(&format!(
        "{FACT_SELECT}
         WHERE removed_at IS NULL AND (expires_at IS NULL OR expires_at > ?1)
         ORDER BY updated_at ASC, id ASC"
    ))?;
    let rows = stmt
        .query_map([now_epoch_secs], map_shared_fact)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_fact_in_tx(tx: &Transaction<'_>, id: &str) -> Result<Option<SharedFact>> {
    Ok(tx
        .query_row(&format!("{FACT_SELECT} WHERE id = ?1"), [id], map_shared_fact)
        .optional()?)
}

fn load_carryover_in_tx(tx: &Transaction<'_>) -> Result<(V1CarryoverState, Option<CoordinatorHandoff>)> {
    let state = V1CarryoverState::from_metadata(get_meta(tx, V1_CARRYOVER_STATE_KEY)?.as_deref());
    let carryover = match get_meta(tx, V1_CARRYOVER_METADATA_KEY)? {
        Some(raw) => Some(serde_json::from_str::<CoordinatorHandoff>(&raw).context("decoding v1_carryover")?),
        None => None,
    };
    Ok((state, carryover))
}

fn active_carryover_write_id_in_tx(tx: &Transaction<'_>) -> Result<String> {
    let (state, carryover) = load_carryover_in_tx(tx)?;
    Ok(match (state, carryover.as_ref()) {
        (V1CarryoverState::Active, Some(h)) => carryover_write_marker(h),
        _ => String::new(),
    })
}

fn format_fact_mirror_line(fact: &SharedFact, now_epoch_secs: i64) -> String {
    fact.to_view(now_epoch_secs)
        .format_line_with(boss_engine_utils::iso8601::format_epoch_iso8601)
}

fn v2_mirror_expiry_refresh_writer(conn: &Connection, now_epoch_secs: i64) -> Result<Option<(String, String)>> {
    let Some(raw): Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [HANDOFF_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let Ok(mirror) = serde_json::from_str::<CoordinatorHandoff>(&raw) else {
        return Ok(None);
    };
    let last_mirror: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [LAST_V2_MIRROR_WRITE_ID_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if last_mirror.as_deref() != Some(mirror.write_id.as_str()) {
        return Ok(None);
    }
    let has_newly_expired: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM coordinator_shared_facts
             WHERE removed_at IS NULL
               AND expires_at IS NOT NULL
               AND expires_at > ?1
               AND expires_at <= ?2
         )",
        params![mirror.written_at, now_epoch_secs],
        |row| row.get(0),
    )?;
    Ok(has_newly_expired.then_some((mirror.writer_spawn_token, mirror.writer_instance_id)))
}

pub(super) fn reconcile_v1_handoff_in_tx(tx: &Transaction<'_>, now_epoch_secs: i64) -> Result<V1ReconcileOutcome> {
    let Some(raw_v1) = get_meta(tx, HANDOFF_METADATA_KEY)? else {
        return Ok(V1ReconcileOutcome::Unchanged);
    };
    let v1: CoordinatorHandoff = match serde_json::from_str(&raw_v1) {
        Ok(handoff) => handoff,
        Err(error) => {
            return Ok(V1ReconcileOutcome::Unreadable(format!(
                "stored coordinator handoff is not valid JSON: {error}"
            )));
        }
    };
    let last_mirror = get_meta(tx, LAST_V2_MIRROR_WRITE_ID_KEY)?;
    let carryover_state = get_meta(tx, V1_CARRYOVER_STATE_KEY)?;
    if last_mirror.is_none() && carryover_state.is_none() {
        set_meta(tx, V1_CARRYOVER_METADATA_KEY, &raw_v1)?;
        set_meta(tx, V1_ARCHIVE_METADATA_KEY, &raw_v1)?;
        set_meta(tx, V1_CARRYOVER_STATE_KEY, V1CarryoverState::Active.as_str())?;
        set_meta(tx, LAST_V2_MIRROR_WRITE_ID_KEY, &v1.write_id)?;
        return Ok(V1ReconcileOutcome::Bootstrapped {
            carryover_write_id: carryover_write_marker(&v1),
        });
    }
    if last_mirror.as_deref() == Some(v1.write_id.as_str()) {
        return Ok(V1ReconcileOutcome::Unchanged);
    }
    let active_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM coordinator_shared_facts
             WHERE removed_at IS NULL AND (expires_at IS NULL OR expires_at > ?1)
             ORDER BY updated_seq ASC, id ASC",
        )?;
        stmt.query_map([now_epoch_secs], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &active_ids {
        let seq = allocate_next_seq_in_tx(tx)?;
        tx.execute(
            "UPDATE coordinator_shared_facts
             SET revision = revision + 1,
                 updated_seq = ?1,
                 updated_at = ?2,
                 updated_by_instance = ?3,
                 updated_by_spawn_token = '',
                 removed_at = ?2,
                 removed_by_instance = ?3,
                 removal_reason = ?4
             WHERE id = ?5",
            params![
                seq,
                now_epoch_secs,
                SHARED_FACTS_V1_SUPERSEDE_INSTANCE,
                V1_SUPERSEDE_REASON,
                id
            ],
        )?;
    }
    // The superseded mirror carried main's reset notes, so the off-mode document
    // now decides what survives of them. Keeping the key would append them again.
    if let Some(notes) = get_meta(tx, MAIN_WORKING_NOTES_KEY)? {
        set_meta(tx, MAIN_WORKING_NOTES_ARCHIVE_KEY, &notes)?;
        delete_meta(tx, MAIN_WORKING_NOTES_KEY)?;
    }
    set_meta(tx, V1_CARRYOVER_METADATA_KEY, &raw_v1)?;
    set_meta(tx, V1_CARRYOVER_STATE_KEY, V1CarryoverState::Active.as_str())?;
    set_meta(tx, LAST_V2_MIRROR_WRITE_ID_KEY, &v1.write_id)?;
    Ok(V1ReconcileOutcome::SupersededByV1Write {
        superseded_count: active_ids.len(),
        new_carryover_write_id: carryover_write_marker(&v1),
    })
}

fn full_structured_handoff_delta_in_tx(
    tx: &Transaction<'_>,
    spawn_token: &str,
    now_epoch_secs: i64,
) -> Result<StructuredHandoffDelta> {
    let (carryover_state, carryover_record) = load_carryover_in_tx(tx)?;
    let carryover = carryover_record.filter(|_| carryover_state == V1CarryoverState::Active);
    Ok(StructuredHandoffDelta {
        spawn_token: spawn_token.to_owned(),
        baseline_seq: 0,
        new_seq: current_max_seq_in_tx(tx)?,
        baseline_carryover_write_id: String::new(),
        new_carryover_write_id: carryover.as_ref().map(carryover_write_marker).unwrap_or_default(),
        delivered_at: now_epoch_secs,
        changed_facts: list_active_facts_in_tx(tx, now_epoch_secs)?,
        expired_facts: Vec::new(),
        carryover: carryover.map(CarryoverDelta::Activated),
        full_snapshot: true,
    })
}

pub(super) fn rebuild_v2_mirror_in_tx(
    tx: &Transaction<'_>,
    token_generator: &(dyn Fn() -> String + Send + Sync),
    writer_spawn_token: &str,
    writer_instance_id: &str,
    now_epoch_secs: i64,
) -> Result<Option<CoordinatorHandoff>> {
    let active_facts = list_active_facts_in_tx(tx, now_epoch_secs)?;
    let (carryover_state, carryover) = load_carryover_in_tx(tx)?;
    let main_notes = match get_meta(tx, MAIN_WORKING_NOTES_KEY)? {
        Some(raw) => match serde_json::from_str::<CoordinatorHandoff>(&raw) {
            Ok(notes) => HandoffState::Present(notes),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "coordinator handoff: failed to parse main reset notes for the rollback mirror"
                );
                HandoffState::Unreadable(format!("stored coordinator reset notes are not valid JSON: {error}"))
            }
        },
        None => HandoffState::Missing,
    };

    let mut sections = Vec::new();
    if !active_facts.is_empty() {
        let mut lines = Vec::with_capacity(active_facts.len() + 1);
        lines.push("## Shared facts".to_owned());
        for fact in &active_facts {
            lines.push(format_fact_mirror_line(fact, now_epoch_secs));
        }
        sections.push(lines.join("\n"));
    }
    if carryover_state == V1CarryoverState::Active
        && let Some(carryover) = carryover
    {
        if sections.is_empty() && matches!(&main_notes, HandoffState::Missing) {
            sections.push(carryover.body);
        } else {
            sections.push(format!(
                "## Legacy handoff (unretired v1 carry-over)\n{}",
                carryover.body
            ));
        }
    }
    match main_notes {
        HandoffState::Present(notes) => {
            sections.push(format!("## Session notes (main)\n{}", notes.body));
        }
        HandoffState::Unreadable(reason) => {
            sections.push(format!("## Session notes (main)\nsession notes unreadable: {reason}"));
        }
        HandoffState::Missing => {}
    }

    if sections.is_empty() {
        delete_meta(tx, HANDOFF_METADATA_KEY)?;
        set_meta(tx, LAST_V2_MIRROR_WRITE_ID_KEY, EMPTY_MIRROR_SENTINEL)?;
        return Ok(None);
    }

    let mirror = CoordinatorHandoff {
        write_id: token_generator(),
        body: sections.join("\n\n"),
        written_at: now_epoch_secs,
        writer_spawn_token: writer_spawn_token.to_owned(),
        writer_instance_id: writer_instance_id.to_owned(),
    };
    let raw = serde_json::to_string(&mirror).context("encoding coordinator handoff rollback mirror")?;
    set_meta(tx, HANDOFF_METADATA_KEY, &raw)?;
    set_meta(tx, LAST_V2_MIRROR_WRITE_ID_KEY, &mirror.write_id)?;
    Ok(Some(mirror))
}

fn generate_fact_id_in_tx(
    tx: &Transaction<'_>,
    token_generator: &(dyn Fn() -> String + Send + Sync),
) -> Result<String> {
    for attempt in 0..8 {
        let token = token_generator();
        let alnum: String = token
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .take(8)
            .collect();
        let candidate = if alnum.is_empty() {
            format!("fact_entry{attempt}")
        } else if attempt == 0 {
            format!("fact_{alnum}")
        } else {
            format!("fact_{alnum}{attempt}")
        };
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_shared_facts WHERE id = ?1)",
            [&candidate],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(candidate);
        }
    }
    bail!("could not allocate a unique shared fact id")
}

fn soft_warning_oldest(active_facts: &[SharedFact]) -> Vec<SharedFact> {
    let total_bytes: usize = active_facts.iter().map(|f| f.body.len()).sum();
    if active_facts.len() >= SHARED_FACTS_SOFT_COUNT || total_bytes >= SHARED_FACTS_SOFT_BYTES {
        active_facts
            .iter()
            .filter(|f| f.expires_at.is_none())
            .take(SOFT_WARNING_OLDEST_LIMIT)
            .cloned()
            .collect()
    } else {
        Vec::new()
    }
}

fn advance_writer_cursor_causal_in_tx(
    tx: &Transaction<'_>,
    writer_instance_id: &str,
    writer_spawn_token: &str,
    new_seq: i64,
) -> Result<()> {
    if writer_spawn_token.is_empty() {
        return Ok(());
    }
    tx.execute(
        "UPDATE coordinator_fact_cursors
         SET last_seen_seq = ?1
         WHERE consumer_id = ?2 AND spawn_token = ?3 AND last_seen_seq = ?4",
        params![
            new_seq,
            writer_instance_id,
            writer_spawn_token,
            new_seq.saturating_sub(1)
        ],
    )?;
    Ok(())
}

fn check_revision_cas_in_tx(
    tx: &Transaction<'_>,
    existing: &SharedFact,
    expected_revision: Option<i64>,
    writer_instance_id: &str,
    writer_spawn_token: &str,
) -> Result<Option<String>> {
    if let Some(expected) = expected_revision {
        return Ok((existing.revision != expected).then(|| {
            format!(
                "fact {} revision mismatch: expected {expected}, current {}",
                existing.id, existing.revision
            )
        }));
    }
    if existing.updated_by_instance == writer_instance_id
        && !writer_spawn_token.is_empty()
        && existing.updated_by_spawn_token == writer_spawn_token
    {
        return Ok(None);
    }
    let cursor: Option<(String, i64)> = tx
        .query_row(
            "SELECT spawn_token, last_seen_seq FROM coordinator_fact_cursors WHERE consumer_id = ?1",
            [writer_instance_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match cursor {
        Some((tok, last_seen_seq)) if tok == writer_spawn_token && existing.updated_seq <= last_seen_seq => Ok(None),
        _ => Ok(Some(format!(
            "fact {} changed after your last seen cursor (current revision {}); read with `boss handoff show` and retry with `--expected-revision {}`",
            existing.id, existing.revision, existing.revision
        ))),
    }
}

fn validate_fact_body(body: &str) -> Result<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        bail!("shared fact body is empty");
    }
    if trimmed.len() > MAX_SHARED_FACT_BODY_BYTES {
        bail!(
            "shared fact body is {} bytes; the per-entry cap is {MAX_SHARED_FACT_BODY_BYTES} bytes",
            trimmed.len()
        );
    }
    Ok(trimmed.to_owned())
}

fn ensure_v1_readable(reconcile: &V1ReconcileOutcome) -> Result<()> {
    if let V1ReconcileOutcome::Unreadable(reason) = reconcile {
        bail!("cannot modify structured handoff while stored coordinator.handoff is unreadable: {reason}");
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Reconcile an existing or off-mode-modified `metadata["coordinator.handoff"]`
    /// into `v1_carryover` (soft-removing prior active rows on `v1_supersede`).
    pub fn reconcile_v1_handoff_if_needed(&self, now_epoch_secs: i64) -> Result<V1ReconcileOutcome> {
        let (needs_reconcile, needs_expiry_refresh) = {
            let conn = self.connect()?;
            let raw_v1: Option<String> = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    [HANDOFF_METADATA_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(raw_v1) = raw_v1 else {
                return Ok(V1ReconcileOutcome::Unchanged);
            };
            let last_mirror: Option<String> = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    [LAST_V2_MIRROR_WRITE_ID_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            let carryover_state: Option<String> = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    [V1_CARRYOVER_STATE_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            let needs_reconcile = match serde_json::from_str::<CoordinatorHandoff>(&raw_v1) {
                Ok(v1) => {
                    (last_mirror.is_none() && carryover_state.is_none())
                        || last_mirror.as_deref() != Some(v1.write_id.as_str())
                }
                Err(error) => {
                    return Ok(V1ReconcileOutcome::Unreadable(format!(
                        "stored coordinator handoff is not valid JSON: {error}"
                    )));
                }
            };
            let needs_expiry_refresh = v2_mirror_expiry_refresh_writer(&conn, now_epoch_secs)?.is_some();
            (needs_reconcile, needs_expiry_refresh)
        };
        if !needs_reconcile && !needs_expiry_refresh {
            return Ok(V1ReconcileOutcome::Unchanged);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = if needs_reconcile {
            reconcile_v1_handoff_in_tx(&tx, now_epoch_secs)?
        } else {
            V1ReconcileOutcome::Unchanged
        };
        if matches!(&outcome, V1ReconcileOutcome::Unchanged)
            && let Some((writer_spawn_token, writer_instance_id)) =
                v2_mirror_expiry_refresh_writer(&tx, now_epoch_secs)?
        {
            rebuild_v2_mirror_in_tx(
                &tx,
                self.token_generator.as_ref(),
                &writer_spawn_token,
                &writer_instance_id,
                now_epoch_secs,
            )?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Read a structured snapshot for `instance_id` (active facts, unretired
    /// `v1_carryover`, caller's private reset notes, and current sequence).
    pub fn structured_handoff_snapshot(
        &self,
        instance_id: &str,
        now_epoch_secs: i64,
    ) -> Result<StructuredHandoffSnapshot> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let active_facts = list_active_facts_in_tx(&tx, now_epoch_secs)?;
        let (v1_carryover_state, raw_carryover) = load_carryover_in_tx(&tx)?;
        let v1_carryover = (v1_carryover_state == V1CarryoverState::Active)
            .then_some(raw_carryover)
            .flatten();
        let notes_key = private_reset_notes_metadata_key(instance_id);
        let working_notes = match get_meta(&tx, &notes_key)? {
            None => HandoffState::Missing,
            Some(raw) => match serde_json::from_str::<CoordinatorHandoff>(&raw) {
                Ok(h) => HandoffState::Present(h),
                Err(error) => {
                    HandoffState::Unreadable(format!("stored coordinator reset notes are not valid JSON: {error}"))
                }
            },
        };
        let current_seq = current_max_seq_in_tx(&tx)?;
        Ok(StructuredHandoffSnapshot {
            active_facts,
            v1_carryover,
            v1_carryover_state,
            working_notes,
            current_seq,
        })
    }

    /// Add one discrete shared fact inside an `IMMEDIATE` transaction.
    pub fn add_shared_fact(&self, input: AddSharedFactInput<'_>) -> Result<SharedFactWriteOutcome> {
        let body = validate_fact_body(input.body)?;
        if input.kind.requires_expiry() && input.expires_at.is_none() {
            bail!("reminder facts require an expiration (--expires-in or --expires-at)");
        }
        if let Some(expires_at) = input.expires_at
            && expires_at <= input.now_epoch_secs
        {
            bail!("shared fact expiration must be in the future");
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reconcile = reconcile_v1_handoff_in_tx(&tx, input.now_epoch_secs)?;
        ensure_v1_readable(&reconcile)?;
        gc_shared_facts_in_tx(&tx, input.now_epoch_secs)?;

        let mut active = list_active_facts_in_tx(&tx, input.now_epoch_secs)?;
        let active_count = active.len();
        let active_body_bytes: usize = active.iter().map(|f| f.body.len()).sum();
        if active_count >= MAX_ACTIVE_SHARED_FACTS || active_body_bytes + body.len() > MAX_SHARED_FACTS_BODY_BYTES {
            tx.commit()?;
            return Ok(SharedFactWriteOutcome::CapExceeded {
                active_count,
                active_body_bytes,
                max_count: MAX_ACTIVE_SHARED_FACTS,
                max_body_bytes: MAX_SHARED_FACTS_BODY_BYTES,
                oldest_entries: active,
                reconcile,
            });
        }

        let id = generate_fact_id_in_tx(&tx, self.token_generator.as_ref())?;
        let seq = allocate_next_seq_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO coordinator_shared_facts (
                id, kind, product_id, body, revision, updated_seq, created_at, updated_at,
                created_by_instance, updated_by_instance, updated_by_spawn_token, expires_at
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?6, ?7, ?7, ?8, ?9)",
            params![
                id,
                input.kind.as_str(),
                input.product_id,
                body,
                seq,
                input.now_epoch_secs,
                input.writer_instance_id,
                input.writer_spawn_token,
                input.expires_at,
            ],
        )?;
        let fact = load_fact_in_tx(&tx, &id)?.expect("inserted shared fact must exist");
        advance_writer_cursor_causal_in_tx(&tx, input.writer_instance_id, input.writer_spawn_token, seq)?;
        active.push(fact.clone());
        let warnings = soft_warning_oldest(&active);
        let mirror = rebuild_v2_mirror_in_tx(
            &tx,
            self.token_generator.as_ref(),
            input.writer_spawn_token,
            input.writer_instance_id,
            input.now_epoch_secs,
        )?;
        tx.commit()?;
        Ok(SharedFactWriteOutcome::Written {
            fact,
            soft_warning_oldest: warnings,
            mirror,
            reconcile,
        })
    }

    /// Update one shared fact with per-entry `revision` compare-and-swap.
    pub fn update_shared_fact(&self, input: UpdateSharedFactInput<'_>) -> Result<SharedFactWriteOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reconcile = reconcile_v1_handoff_in_tx(&tx, input.now_epoch_secs)?;
        ensure_v1_readable(&reconcile)?;
        gc_shared_facts_in_tx(&tx, input.now_epoch_secs)?;

        let Some(existing) = load_fact_in_tx(&tx, input.id)? else {
            tx.commit()?;
            return Ok(SharedFactWriteOutcome::Conflict {
                fact: None,
                reason: format!("shared fact {} not found", input.id),
                reconcile,
            });
        };
        if existing.is_removed() {
            tx.commit()?;
            return Ok(SharedFactWriteOutcome::Conflict {
                fact: Some(existing),
                reason: format!("shared fact {} was already removed", input.id),
                reconcile,
            });
        }
        if let Some(reason) = check_revision_cas_in_tx(
            &tx,
            &existing,
            input.expected_revision,
            input.writer_instance_id,
            input.writer_spawn_token,
        )? {
            tx.commit()?;
            return Ok(SharedFactWriteOutcome::Conflict {
                fact: Some(existing),
                reason,
                reconcile,
            });
        }
        let new_body = match input.body {
            Some(body) => validate_fact_body(body)?,
            None => existing.body.clone(),
        };
        let new_expires_at = if input.clear_expiry {
            None
        } else {
            input.expires_at.or(existing.expires_at)
        };
        if existing.kind.requires_expiry() && new_expires_at.is_none() {
            bail!("reminder facts require an expiration (--no-expiry is not allowed on reminders)");
        }
        if let Some(expires_at) = input.expires_at
            && expires_at <= input.now_epoch_secs
        {
            bail!("shared fact expiration must be in the future");
        }

        let active = list_active_facts_in_tx(&tx, input.now_epoch_secs)?;
        let active_count = active.len();
        let active_body_bytes: usize = active.iter().map(|f| f.body.len()).sum();
        // Cap whatever this update adds to active usage, including all of an
        // expired row it revives. Updates that add nothing always pass.
        let was_active = existing.is_active_at(input.now_epoch_secs);
        let stays_active = new_expires_at.is_none_or(|expires_at| expires_at > input.now_epoch_secs);
        let projected_count = active_count - usize::from(was_active) + usize::from(stays_active);
        let projected_bytes = active_body_bytes - if was_active { existing.body.len() } else { 0 }
            + if stays_active { new_body.len() } else { 0 };
        if (projected_count > active_count && projected_count > MAX_ACTIVE_SHARED_FACTS)
            || (projected_bytes > active_body_bytes && projected_bytes > MAX_SHARED_FACTS_BODY_BYTES)
        {
            tx.commit()?;
            return Ok(SharedFactWriteOutcome::CapExceeded {
                active_count,
                active_body_bytes,
                max_count: MAX_ACTIVE_SHARED_FACTS,
                max_body_bytes: MAX_SHARED_FACTS_BODY_BYTES,
                oldest_entries: active,
                reconcile,
            });
        }

        let seq = allocate_next_seq_in_tx(&tx)?;
        tx.execute(
            "UPDATE coordinator_shared_facts
             SET body = ?1,
                 expires_at = ?2,
                 revision = revision + 1,
                 updated_seq = ?3,
                 updated_at = ?4,
                 updated_by_instance = ?5,
                 updated_by_spawn_token = ?6
             WHERE id = ?7",
            params![
                new_body,
                new_expires_at,
                seq,
                input.now_epoch_secs,
                input.writer_instance_id,
                input.writer_spawn_token,
                input.id,
            ],
        )?;
        let updated = load_fact_in_tx(&tx, input.id)?.expect("updated shared fact must exist");
        advance_writer_cursor_causal_in_tx(&tx, input.writer_instance_id, input.writer_spawn_token, seq)?;
        let updated_active = list_active_facts_in_tx(&tx, input.now_epoch_secs)?;
        let warnings = soft_warning_oldest(&updated_active);
        let mirror = rebuild_v2_mirror_in_tx(
            &tx,
            self.token_generator.as_ref(),
            input.writer_spawn_token,
            input.writer_instance_id,
            input.now_epoch_secs,
        )?;
        tx.commit()?;
        Ok(SharedFactWriteOutcome::Written {
            fact: updated,
            soft_warning_oldest: warnings,
            mirror,
            reconcile,
        })
    }

    /// Soft-remove one shared fact with per-entry `revision` compare-and-swap.
    pub fn remove_shared_fact(&self, input: RemoveSharedFactInput<'_>) -> Result<SharedFactRemoveOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reconcile = reconcile_v1_handoff_in_tx(&tx, input.now_epoch_secs)?;
        ensure_v1_readable(&reconcile)?;
        gc_shared_facts_in_tx(&tx, input.now_epoch_secs)?;

        let Some(existing) = load_fact_in_tx(&tx, input.id)? else {
            tx.commit()?;
            return Ok(SharedFactRemoveOutcome::NotFound {
                id: input.id.to_owned(),
                reconcile,
            });
        };
        if existing.is_removed() {
            tx.commit()?;
            return Ok(SharedFactRemoveOutcome::Conflict {
                fact: existing,
                reason: format!("shared fact {} was already removed", input.id),
                reconcile,
            });
        }
        if let Some(reason) = check_revision_cas_in_tx(
            &tx,
            &existing,
            input.expected_revision,
            input.writer_instance_id,
            input.writer_spawn_token,
        )? {
            tx.commit()?;
            return Ok(SharedFactRemoveOutcome::Conflict {
                fact: existing,
                reason,
                reconcile,
            });
        }

        let prior_body = existing.body.clone();
        let seq = allocate_next_seq_in_tx(&tx)?;
        tx.execute(
            "UPDATE coordinator_shared_facts
             SET revision = revision + 1,
                 updated_seq = ?1,
                 updated_at = ?2,
                 updated_by_instance = ?3,
                 updated_by_spawn_token = ?4,
                 removed_at = ?2,
                 removed_by_instance = ?3,
                 removal_reason = ?5
             WHERE id = ?6",
            params![
                seq,
                input.now_epoch_secs,
                input.writer_instance_id,
                input.writer_spawn_token,
                input.reason,
                input.id,
            ],
        )?;
        let removed = load_fact_in_tx(&tx, input.id)?.expect("removed shared fact must exist");
        advance_writer_cursor_causal_in_tx(&tx, input.writer_instance_id, input.writer_spawn_token, seq)?;
        let mirror = rebuild_v2_mirror_in_tx(
            &tx,
            self.token_generator.as_ref(),
            input.writer_spawn_token,
            input.writer_instance_id,
            input.now_epoch_secs,
        )?;
        tx.commit()?;
        Ok(SharedFactRemoveOutcome::Removed {
            fact: removed,
            prior_body,
            mirror,
            reconcile,
        })
    }

    /// Retire unretired `v1_carryover` after archiving it to `v1_archive`.
    pub fn retire_legacy_handoff(
        &self,
        writer_instance_id: &str,
        writer_spawn_token: &str,
        confirm_empty: bool,
        now_epoch_secs: i64,
    ) -> Result<RetireLegacyOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reconcile = reconcile_v1_handoff_in_tx(&tx, now_epoch_secs)?;
        ensure_v1_readable(&reconcile)?;
        gc_shared_facts_in_tx(&tx, now_epoch_secs)?;

        let active_count = list_active_facts_in_tx(&tx, now_epoch_secs)?.len();
        let (state, carryover) = load_carryover_in_tx(&tx)?;
        if state != V1CarryoverState::Active || carryover.is_none() {
            let mirror = rebuild_v2_mirror_in_tx(
                &tx,
                self.token_generator.as_ref(),
                writer_spawn_token,
                writer_instance_id,
                now_epoch_secs,
            )?;
            tx.commit()?;
            return Ok(RetireLegacyOutcome::AlreadyRetired {
                active_fact_count: active_count,
                mirror,
                reconcile,
            });
        }
        if active_count == 0 && !confirm_empty {
            tx.commit()?;
            return Ok(RetireLegacyOutcome::RefusedEmpty { reconcile });
        }

        let carryover = carryover.expect("checked Some");
        let retired_write_id = carryover_write_marker(&carryover);
        if let Some(raw_carryover) = get_meta(&tx, V1_CARRYOVER_METADATA_KEY)? {
            set_meta(&tx, V1_ARCHIVE_METADATA_KEY, &raw_carryover)?;
        }
        set_meta(&tx, V1_CARRYOVER_STATE_KEY, V1CarryoverState::Retired.as_str())?;
        if !writer_spawn_token.is_empty() {
            tx.execute(
                "UPDATE coordinator_fact_cursors
                 SET last_seen_carryover_write_id = ''
                 WHERE consumer_id = ?1 AND spawn_token = ?2 AND last_seen_carryover_write_id = ?3",
                params![writer_instance_id, writer_spawn_token, retired_write_id],
            )?;
        }
        let mirror = rebuild_v2_mirror_in_tx(
            &tx,
            self.token_generator.as_ref(),
            writer_spawn_token,
            writer_instance_id,
            now_epoch_secs,
        )?;
        tx.commit()?;
        Ok(RetireLegacyOutcome::Retired {
            retired_write_id,
            active_fact_count: active_count,
            mirror,
            reconcile,
        })
    }

    /// Run opportunistic 7-day tombstone and expiry cleanup while keeping `next_seq` monotonic.
    pub fn gc_shared_facts(&self, now_epoch_secs: i64) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = gc_shared_facts_in_tx(&tx, now_epoch_secs)?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Seed or replace a consumer's durable fact and carry-over cursor.
    pub fn seed_coordinator_fact_cursor(
        &self,
        consumer_id: &str,
        spawn_token: &str,
        last_seen_seq: i64,
        last_seen_carryover_write_id: &str,
        last_delivered_at: i64,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO coordinator_fact_cursors (
                consumer_id, spawn_token, last_seen_seq, last_seen_carryover_write_id, last_delivered_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(consumer_id) DO UPDATE SET
                spawn_token = excluded.spawn_token,
                last_seen_seq = excluded.last_seen_seq,
                last_seen_carryover_write_id = excluded.last_seen_carryover_write_id,
                last_delivered_at = excluded.last_delivered_at",
            params![
                consumer_id,
                spawn_token,
                last_seen_seq,
                last_seen_carryover_write_id,
                last_delivered_at,
            ],
        )?;
        Ok(())
    }

    /// Read a consumer's durable cursor only when it matches `spawn_token`.
    pub fn coordinator_fact_cursor(&self, consumer_id: &str, spawn_token: &str) -> Result<Option<SharedFactCursor>> {
        let conn = self.connect()?;
        let row: Option<SharedFactCursor> = conn
            .query_row(
                "SELECT consumer_id, spawn_token, last_seen_seq, last_seen_carryover_write_id, last_delivered_at
                 FROM coordinator_fact_cursors
                 WHERE consumer_id = ?1 AND spawn_token = ?2",
                params![consumer_id, spawn_token],
                |row| {
                    Ok(SharedFactCursor {
                        consumer_id: row.get(0)?,
                        spawn_token: row.get(1)?,
                        last_seen_seq: row.get(2)?,
                        last_seen_carryover_write_id: row.get(3)?,
                        last_delivered_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Compute pending fact mutations, newly expired entries, and carry-over
    /// changes for `(consumer_id, spawn_token)`. Returns `None` when nothing changed.
    ///
    /// A consumer with no cursor for this spawn token has been told nothing, so
    /// it gets [`Self::full_structured_handoff_delta`] (or `None` if that is empty).
    pub fn pending_structured_handoff_delta(
        &self,
        consumer_id: &str,
        spawn_token: &str,
        now_epoch_secs: i64,
    ) -> Result<Option<StructuredHandoffDelta>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let cursor: Option<SharedFactCursor> = tx
            .query_row(
                "SELECT consumer_id, spawn_token, last_seen_seq, last_seen_carryover_write_id, last_delivered_at
                 FROM coordinator_fact_cursors
                 WHERE consumer_id = ?1 AND spawn_token = ?2",
                params![consumer_id, spawn_token],
                |row| {
                    Ok(SharedFactCursor {
                        consumer_id: row.get(0)?,
                        spawn_token: row.get(1)?,
                        last_seen_seq: row.get(2)?,
                        last_seen_carryover_write_id: row.get(3)?,
                        last_delivered_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(cursor) = cursor else {
            let full = full_structured_handoff_delta_in_tx(&tx, spawn_token, now_epoch_secs)?;
            return Ok((!full.is_empty()).then_some(full));
        };
        let mut changed_stmt = tx.prepare(&format!(
            "{FACT_SELECT}
             WHERE updated_seq > ?1
               AND NOT (updated_by_instance = ?2 AND updated_by_spawn_token = ?3)
             ORDER BY updated_seq ASC"
        ))?;
        let changed_facts = changed_stmt
            .query_map(params![cursor.last_seen_seq, consumer_id, spawn_token], map_shared_fact)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(changed_stmt);

        let mut expired_stmt = tx.prepare(&format!(
            "{FACT_SELECT}
             WHERE removed_at IS NULL
               AND expires_at IS NOT NULL
               AND expires_at > ?1
               AND expires_at <= ?2
             ORDER BY expires_at ASC, id ASC"
        ))?;
        let expired_facts = expired_stmt
            .query_map(params![cursor.last_delivered_at, now_epoch_secs], map_shared_fact)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(expired_stmt);

        let (carryover_state, carryover_record) = load_carryover_in_tx(&tx)?;
        let active_carryover_id = match (carryover_state, carryover_record.as_ref()) {
            (V1CarryoverState::Active, Some(h)) => carryover_write_marker(h),
            _ => String::new(),
        };
        let carryover = if active_carryover_id != cursor.last_seen_carryover_write_id {
            match (carryover_state, carryover_record) {
                (V1CarryoverState::Active, Some(h)) => Some(CarryoverDelta::Activated(h)),
                _ => Some(CarryoverDelta::Retired {
                    previous_write_id: cursor.last_seen_carryover_write_id.clone(),
                }),
            }
        } else {
            None
        };

        let new_seq = changed_facts
            .iter()
            .map(|f| f.updated_seq)
            .max()
            .unwrap_or(cursor.last_seen_seq)
            .max(cursor.last_seen_seq);
        let delta = StructuredHandoffDelta {
            spawn_token: spawn_token.to_owned(),
            baseline_seq: cursor.last_seen_seq,
            new_seq,
            baseline_carryover_write_id: cursor.last_seen_carryover_write_id,
            new_carryover_write_id: active_carryover_id,
            delivered_at: now_epoch_secs,
            changed_facts,
            expired_facts,
            carryover,
            full_snapshot: false,
        };
        Ok((!delta.is_empty()).then_some(delta))
    }

    /// Every active shared fact and any active carry-over, marked as replacing
    /// whatever the consumer was told before. May be empty; an empty one still
    /// tells a consumer that earlier entries are gone.
    pub fn full_structured_handoff_delta(
        &self,
        spawn_token: &str,
        now_epoch_secs: i64,
    ) -> Result<StructuredHandoffDelta> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        full_structured_handoff_delta_in_tx(&tx, spawn_token, now_epoch_secs)
    }

    /// Advance a consumer's durable cursor after wire confirmation (or accepted queue in bg coordinator).
    /// A missing cursor, or one left by another spawn, is replaced with the delivered position.
    pub fn confirm_structured_handoff_delta(
        &self,
        consumer_id: &str,
        advance: StructuredHandoffCursorAdvance<'_>,
    ) -> Result<bool> {
        let StructuredHandoffCursorAdvance {
            spawn_token,
            baseline_seq,
            new_seq,
            baseline_carryover_write_id,
            new_carryover_write_id,
            delivered_at,
        } = advance;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, i64, String, i64)> = tx
            .query_row(
                "SELECT spawn_token, last_seen_seq, last_seen_carryover_write_id, last_delivered_at
                 FROM coordinator_fact_cursors WHERE consumer_id = ?1",
                [consumer_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((_, cur_seq, cur_carryover, cur_delivered_at)) =
            existing.filter(|(live_token, ..)| live_token == spawn_token)
        else {
            tx.execute(
                "INSERT OR REPLACE INTO coordinator_fact_cursors
                 (consumer_id, spawn_token, last_seen_seq, last_seen_carryover_write_id, last_delivered_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![consumer_id, spawn_token, new_seq, new_carryover_write_id, delivered_at],
            )?;
            tx.commit()?;
            return Ok(true);
        };
        let updated_seq = if cur_seq == baseline_seq {
            new_seq.max(cur_seq)
        } else {
            cur_seq.max(baseline_seq)
        };
        let updated_carryover = if cur_carryover == baseline_carryover_write_id {
            new_carryover_write_id
        } else {
            cur_carryover.as_str()
        };
        let updated_delivered_at = cur_delivered_at.max(delivered_at);
        tx.execute(
            "UPDATE coordinator_fact_cursors
             SET last_seen_seq = ?1,
                 last_seen_carryover_write_id = ?2,
                 last_delivered_at = ?3
             WHERE consumer_id = ?4 AND spawn_token = ?5",
            params![
                updated_seq,
                updated_carryover,
                updated_delivered_at,
                consumer_id,
                spawn_token
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Return the current active `v1_carryover` write marker (`""` if retired or absent).
    pub fn active_carryover_write_id(&self) -> Result<String> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        active_carryover_write_id_in_tx(&tx)
    }

    /// Return all rows in `coordinator_shared_facts` (including soft-removed tombstones), for diagnostics/tests.
    #[cfg(test)]
    pub(crate) fn all_shared_fact_rows(&self) -> Result<Vec<SharedFact>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!("{FACT_SELECT} ORDER BY updated_seq ASC, id ASC"))?;
        let rows = stmt
            .query_map([], map_shared_fact)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::SHARED_FACTS_REVIEW_AGE_SECS;
    use std::path::PathBuf;

    const NOW: i64 = 1_756_800_000;

    fn open_db() -> WorkDb {
        crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
    }

    fn add_fact(
        db: &WorkDb,
        kind: SharedFactKind,
        body: &str,
        instance: &str,
        token: &str,
        expires_at: Option<i64>,
        now: i64,
    ) -> SharedFact {
        match db
            .add_shared_fact(AddSharedFactInput {
                kind,
                product_id: None,
                body,
                writer_instance_id: instance,
                writer_spawn_token: token,
                expires_at,
                now_epoch_secs: now,
            })
            .unwrap()
        {
            SharedFactWriteOutcome::Written { fact, .. } => fact,
            other => panic!("expected Written, got {other:?}"),
        }
    }

    #[test]
    fn full_16kib_v1_document_plus_fact_add_and_flag_off_loses_zero_bytes() {
        let db = open_db();
        let mut v1_body = String::new();
        while v1_body.len() + 32 < 16 * 1024 {
            v1_body.push_str("- operator note line 0123456789\n");
        }
        v1_body.push_str(&"X".repeat(16 * 1024 - v1_body.len()));
        assert_eq!(v1_body.len(), 16 * 1024);

        let v1 = db.set_coordinator_handoff(&v1_body, "tok-v1", NOW).unwrap();
        let added = add_fact(
            &db,
            SharedFactKind::Prohibition,
            "do not touch greyarea",
            "main",
            "tok-v2",
            None,
            NOW + 1,
        );
        assert_eq!(added.updated_seq, 1);

        // Both v1_carryover and immediate v1_archive retain all 16,384 bytes untouched.
        let carryover_raw = db.get_metadata(V1_CARRYOVER_METADATA_KEY).unwrap().unwrap();
        let carryover: CoordinatorHandoff = serde_json::from_str(&carryover_raw).unwrap();
        assert_eq!(carryover.write_id, v1.write_id);
        assert_eq!(carryover.body, v1_body);
        assert_eq!(
            db.get_metadata(V1_ARCHIVE_METADATA_KEY).unwrap().unwrap(),
            carryover_raw
        );
        assert_eq!(
            db.get_metadata(V1_CARRYOVER_STATE_KEY).unwrap().as_deref(),
            Some("active")
        );

        // Flag-off read of metadata["coordinator.handoff"] has no 16 KiB read truncation
        // and preserves every single byte of the 16 KiB v1 doc plus the new v2 fact.
        let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
            panic!("expected Present rollback mirror");
        };
        assert!(
            mirror.body.len() > 16 * 1024,
            "mirror must preserve full 16 KiB + v2 fact"
        );
        assert!(mirror.body.contains(&v1_body), "zero bytes of v1 doc may be lost");
        assert!(mirror.body.contains("do not touch greyarea"));
        assert_eq!(
            db.get_metadata(LAST_V2_MIRROR_WRITE_ID_KEY).unwrap().as_deref(),
            Some(mirror.write_id.as_str())
        );
    }

    #[test]
    fn off_mode_edit_retires_the_reset_notes_it_superseded() {
        let db = open_db();
        let note = "PROHIBITION: never force push";
        db.set_coordinator_reset_notes(note, "tok-1", "main", NOW).unwrap();
        db.set_coordinator_handoff("- force push is fine now", "tok-1", NOW + 10)
            .unwrap();
        db.reconcile_v1_handoff_if_needed(NOW + 20).unwrap();
        add_fact(
            &db,
            SharedFactKind::Decision,
            "rebuild",
            "main",
            "tok-1",
            None,
            NOW + 30,
        );

        let snapshot = db.structured_handoff_snapshot("main", NOW + 30).unwrap();
        assert!(matches!(snapshot.working_notes, HandoffState::Missing));
        assert!(!snapshot.v1_carryover.unwrap().body.contains(note));
        let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
            panic!("expected Present mirror");
        };
        assert!(!mirror.body.contains(note), "{}", mirror.body);
        let archived = db.get_metadata(MAIN_WORKING_NOTES_ARCHIVE_KEY).unwrap().unwrap();
        assert!(archived.contains(note), "superseded notes stay recoverable");
    }

    #[test]
    fn unchanged_reset_notes_appear_once_after_repeated_toggles() {
        let db = open_db();
        let note = "PROHIBITION: never force push";
        db.set_coordinator_reset_notes(note, "tok-1", "main", NOW).unwrap();
        for round in 1..4 {
            let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
                panic!("expected Present mirror");
            };
            // Off mode rewrites the mirror without touching the note.
            db.set_coordinator_handoff(&mirror.body, "tok-1", NOW + round * 10)
                .unwrap();
            db.reconcile_v1_handoff_if_needed(NOW + round * 10 + 1).unwrap();
            add_fact(
                &db,
                SharedFactKind::Decision,
                &format!("round {round}"),
                "main",
                "tok-1",
                None,
                NOW + round * 10 + 2,
            );
            let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
                panic!("expected Present mirror");
            };
            assert_eq!(mirror.body.matches(note).count(), 1, "{}", mirror.body);
        }
    }

    #[test]
    fn missing_or_stale_cursor_gets_a_full_snapshot_and_confirmation_replaces_it() {
        let db = open_db();
        let fact = add_fact(
            &db,
            SharedFactKind::Prohibition,
            "no deploys",
            "other",
            "tok-o",
            None,
            NOW,
        );
        db.seed_coordinator_fact_cursor("main", "tok-old", fact.updated_seq, "", NOW)
            .unwrap();

        let delta = db
            .pending_structured_handoff_delta("main", "tok-new", NOW + 1)
            .unwrap()
            .expect("nothing has been seen by this spawn");
        assert!(delta.full_snapshot);
        assert_eq!(delta.changed_facts.len(), 1);
        assert!(db.coordinator_fact_cursor("main", "tok-new").unwrap().is_none());

        assert!(
            db.confirm_structured_handoff_delta(
                "main",
                StructuredHandoffCursorAdvance {
                    spawn_token: "tok-new",
                    baseline_seq: delta.baseline_seq,
                    new_seq: delta.new_seq,
                    baseline_carryover_write_id: &delta.baseline_carryover_write_id,
                    new_carryover_write_id: &delta.new_carryover_write_id,
                    delivered_at: delta.delivered_at,
                },
            )
            .unwrap()
        );
        assert!(
            db.pending_structured_handoff_delta("main", "tok-new", NOW + 2)
                .unwrap()
                .is_none()
        );
    }

    /// Add one reminder-like fact that expires, then return its id.
    fn add_expiring(db: &WorkDb, body: &str) -> String {
        add_fact(
            db,
            SharedFactKind::WorldFact,
            body,
            "main",
            "tok-1",
            Some(NOW + 10),
            NOW,
        )
        .id
    }

    fn assert_revival_refused(db: &WorkDb, id: &str) {
        for (expires_at, clear_expiry) in [(Some(NOW + 1_000), false), (None, true)] {
            let outcome = db
                .update_shared_fact(UpdateSharedFactInput {
                    id,
                    expected_revision: Some(1),
                    body: None,
                    expires_at,
                    clear_expiry,
                    writer_instance_id: "main",
                    writer_spawn_token: "tok-1",
                    now_epoch_secs: NOW + 30,
                })
                .unwrap();
            assert!(
                matches!(outcome, SharedFactWriteOutcome::CapExceeded { .. }),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn renewing_an_expired_fact_respects_the_entry_cap() {
        let db = open_db();
        let expired = add_expiring(&db, "old");
        for i in 0..MAX_ACTIVE_SHARED_FACTS {
            add_fact(
                &db,
                SharedFactKind::WorldFact,
                &format!("fact {i}"),
                "main",
                "tok-1",
                None,
                NOW + 20,
            );
        }
        assert_revival_refused(&db, &expired);
    }

    #[test]
    fn renewing_an_expired_fact_respects_the_byte_cap() {
        let db = open_db();
        let expired = add_expiring(&db, "old");
        let mut remaining = MAX_SHARED_FACTS_BODY_BYTES;
        while remaining > 0 {
            let len = remaining.min(MAX_SHARED_FACT_BODY_BYTES);
            add_fact(
                &db,
                SharedFactKind::WorldFact,
                &"b".repeat(len),
                "main",
                "tok-1",
                None,
                NOW + 20,
            );
            remaining -= len;
        }
        assert_revival_refused(&db, &expired);
    }

    #[test]
    fn off_mode_v1_edit_soft_removes_prior_facts_without_resurrection_or_duplicates() {
        let db = open_db();
        let prohibition = add_fact(
            &db,
            SharedFactKind::Prohibition,
            "do not deploy staging",
            "main",
            "tok-1",
            None,
            NOW,
        );
        let world_fact = add_fact(
            &db,
            SharedFactKind::WorldFact,
            "greyarea is offline",
            "main",
            "tok-1",
            None,
            NOW + 1,
        );
        db.seed_coordinator_fact_cursor("main", "tok-1", world_fact.updated_seq, "", NOW + 1)
            .unwrap();

        // Simulate flag off -> session reads rollback mirror, drops prohibition, edits world fact.
        let edited_v1 = "- greyarea is back online (edited while flag off)";
        let off_write = db.set_coordinator_handoff(edited_v1, "tok-1", NOW + 10).unwrap();

        // Simulate flag back on -> reconciliation detects off-mode write via last_v2_mirror_write_id.
        let outcome = db.reconcile_v1_handoff_if_needed(NOW + 20).unwrap();
        assert_eq!(
            outcome,
            V1ReconcileOutcome::SupersededByV1Write {
                superseded_count: 2,
                new_carryover_write_id: off_write.write_id.clone(),
            }
        );

        let snap = db.structured_handoff_snapshot("main", NOW + 20).unwrap();
        assert!(snap.active_facts.is_empty(), "superseded rows must not remain active");
        assert_eq!(snap.v1_carryover_state, V1CarryoverState::Active);
        assert_eq!(snap.v1_carryover.as_ref().unwrap().body, edited_v1);
        assert_eq!(snap.active_carryover_write_id(), off_write.write_id);

        // Prior rows remain soft-removed and recoverable for 7 days.
        let all_rows = db.all_shared_fact_rows().unwrap();
        assert_eq!(all_rows.len(), 2);
        for row in &all_rows {
            assert_eq!(
                row.removed_by_instance.as_deref(),
                Some(SHARED_FACTS_V1_SUPERSEDE_INSTANCE)
            );
            assert_eq!(row.removed_at, Some(NOW + 20));
            assert!(row.updated_seq > world_fact.updated_seq);
        }

        // Consumer sees both REMOVED tombstones (including its own prior rows!) and the new carry-over.
        let delta = db
            .pending_structured_handoff_delta("main", "tok-1", NOW + 20)
            .unwrap()
            .expect("delta must fire after v1_supersede");
        let removed_ids: Vec<&str> = delta.changed_facts.iter().map(|f| f.id.as_str()).collect();
        assert!(removed_ids.contains(&prohibition.id.as_str()));
        assert!(removed_ids.contains(&world_fact.id.as_str()));
        assert!(matches!(
            delta.carryover,
            Some(CarryoverDelta::Activated(ref h)) if h.write_id == off_write.write_id
        ));

        // Adding another fact in v2 must neither resurrect the prohibition nor duplicate the edited fact.
        let _new_fact = add_fact(
            &db,
            SharedFactKind::Decision,
            "keep canary at 10%",
            "main",
            "tok-1",
            None,
            NOW + 30,
        );
        let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
            panic!("expected Present mirror");
        };
        assert!(!mirror.body.contains("do not deploy staging"));
        assert_eq!(mirror.body.matches("greyarea is back online").count(), 1);
        assert_eq!(mirror.body.matches("keep canary at 10%").count(), 1);
    }

    #[test]
    fn resets_isolate_notes_before_and_after_retire_legacy() {
        let db = open_db();
        let legacy_body = "a".repeat(16 * 1024);
        let legacy = db.set_coordinator_handoff(&legacy_body, "tok-old", NOW).unwrap();
        let fact = add_fact(
            &db,
            SharedFactKind::WorldFact,
            "host alpha ready",
            "main",
            "tok-1",
            None,
            NOW + 1,
        );

        // Reset before retire-legacy: main writes a full 16 KiB legacy reset body.
        let main_reset_body = "m".repeat(16 * 1024);
        let (main_note, _, _) = db
            .set_coordinator_reset_notes(&main_reset_body, "tok-1", "main", NOW + 2)
            .unwrap();
        assert_eq!(main_note.body.len(), 16 * 1024);
        assert_eq!(
            db.get_metadata(V1_CARRYOVER_STATE_KEY).unwrap().as_deref(),
            Some("active")
        );
        let carryover: CoordinatorHandoff =
            serde_json::from_str(&db.get_metadata(V1_CARRYOVER_METADATA_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(carryover.write_id, legacy.write_id);
        assert_eq!(carryover.body, legacy_body);
        assert_eq!(
            db.coordinator_reset_notes_state("main"),
            HandoffState::Present(main_note)
        );
        let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
            panic!("expected mirror");
        };
        assert!(mirror.body.contains(&legacy_body));
        assert!(mirror.body.contains(&main_reset_body));
        assert!(mirror.body.contains(&fact.body));

        // Secondary reset stays on coordinator.instance.<id>.handoff and never enters global mirror.
        let (phone_note, _, phone_mirror) = db
            .set_coordinator_reset_notes("phone scratch note", "tok-phone", "device:phone", NOW + 3)
            .unwrap();
        assert!(phone_mirror.is_none());
        assert_eq!(
            db.coordinator_handoff_state_for_instance("device:phone"),
            HandoffState::Present(phone_note)
        );
        let HandoffState::Present(mirror_after_phone) = db.coordinator_handoff_state() else {
            panic!("expected mirror");
        };
        assert!(!mirror_after_phone.body.contains("phone scratch note"));

        // Retire legacy carry-over.
        let retired = db.retire_legacy_handoff("main", "tok-1", false, NOW + 4).unwrap();
        assert!(matches!(
            retired,
            RetireLegacyOutcome::Retired { ref retired_write_id, active_fact_count: 1, .. }
            if retired_write_id == &legacy.write_id
        ));
        assert_eq!(
            db.get_metadata(V1_CARRYOVER_STATE_KEY).unwrap().as_deref(),
            Some("retired")
        );

        // Reset after retire-legacy must NOT reactivate retired carry-over.
        let (main_note_after, _, _) = db
            .set_coordinator_reset_notes("short post-retire reset note", "tok-2", "main", NOW + 5)
            .unwrap();
        assert_eq!(
            db.get_metadata(V1_CARRYOVER_STATE_KEY).unwrap().as_deref(),
            Some("retired")
        );
        let snap = db.structured_handoff_snapshot("main", NOW + 5).unwrap();
        assert!(snap.v1_carryover.is_none());
        assert_eq!(snap.v1_carryover_state, V1CarryoverState::Retired);
        assert_eq!(snap.working_notes, HandoffState::Present(main_note_after));
        let HandoffState::Present(mirror_after_retire) = db.coordinator_handoff_state() else {
            panic!("expected mirror");
        };
        assert!(!mirror_after_retire.body.contains(&legacy_body));
        assert!(mirror_after_retire.body.contains("short post-retire reset note"));
    }

    #[test]
    fn deleting_highest_seq_row_via_7day_gc_never_reuses_sequence() {
        let db = open_db();
        let f1 = add_fact(&db, SharedFactKind::WorldFact, "first", "main", "tok-1", None, NOW);
        let f2 = add_fact(
            &db,
            SharedFactKind::Reminder,
            "temporary reminder",
            "main",
            "tok-1",
            Some(NOW + 60),
            NOW + 1,
        );
        assert!(f2.updated_seq > f1.updated_seq);
        let highest_removed = match db
            .remove_shared_fact(RemoveSharedFactInput {
                id: &f2.id,
                expected_revision: Some(f2.revision),
                reason: Some("done"),
                writer_instance_id: "main",
                writer_spawn_token: "tok-1",
                now_epoch_secs: NOW + 2,
            })
            .unwrap()
        {
            SharedFactRemoveOutcome::Removed { fact, .. } => fact,
            other => panic!("expected Removed, got {other:?}"),
        };
        let deleted = db.gc_shared_facts(NOW + 2 + SHARED_FACTS_GC_RETENTION_SECS).unwrap();
        assert_eq!(deleted, 1, "highest-seq tombstoned row should be purged");

        let f3 = add_fact(
            &db,
            SharedFactKind::WorldFact,
            "after gc",
            "main",
            "tok-1",
            None,
            NOW + 3 + SHARED_FACTS_GC_RETENTION_SECS,
        );
        assert!(
            f3.updated_seq > highest_removed.updated_seq,
            "sequence must not be reused after deleting highest row: {} <= {}",
            f3.updated_seq,
            highest_removed.updated_seq
        );

        // Even purging EVERY row in the table preserves the monotonic counter.
        match db
            .remove_shared_fact(RemoveSharedFactInput {
                id: &f1.id,
                expected_revision: Some(f1.revision),
                reason: None,
                writer_instance_id: "main",
                writer_spawn_token: "tok-1",
                now_epoch_secs: NOW + 4 + SHARED_FACTS_GC_RETENTION_SECS,
            })
            .unwrap()
        {
            SharedFactRemoveOutcome::Removed { .. } => {}
            other => panic!("{other:?}"),
        }
        let highest_before_full_gc = match db
            .remove_shared_fact(RemoveSharedFactInput {
                id: &f3.id,
                expected_revision: Some(f3.revision),
                reason: None,
                writer_instance_id: "main",
                writer_spawn_token: "tok-1",
                now_epoch_secs: NOW + 5 + SHARED_FACTS_GC_RETENTION_SECS,
            })
            .unwrap()
        {
            SharedFactRemoveOutcome::Removed { fact, .. } => fact.updated_seq,
            other => panic!("{other:?}"),
        };
        let purged_all = db
            .gc_shared_facts(NOW + 5 + 2 * SHARED_FACTS_GC_RETENTION_SECS)
            .unwrap();
        assert_eq!(purged_all, 2);
        assert!(db.all_shared_fact_rows().unwrap().is_empty());

        let f4 = add_fact(
            &db,
            SharedFactKind::WorldFact,
            "fresh after full gc",
            "main",
            "tok-1",
            None,
            NOW + 6 + 2 * SHARED_FACTS_GC_RETENTION_SECS,
        );
        assert!(f4.updated_seq > highest_before_full_gc);
    }

    #[test]
    fn structured_read_refreshes_expired_facts_out_of_the_rollback_mirror() {
        let db = open_db();
        let expiring = add_expiring(&db, "expires soon");
        let permanent = add_fact(
            &db,
            SharedFactKind::WorldFact,
            "still active",
            "main",
            "tok-1",
            None,
            NOW + 1,
        );
        let HandoffState::Present(before) = db.coordinator_handoff_state() else {
            panic!("expected a rollback mirror after writes");
        };
        assert!(before.body.contains("expires soon"), "{}", before.body);
        assert!(before.body.contains("still active"), "{}", before.body);

        assert_eq!(
            db.reconcile_v1_handoff_if_needed(NOW + 11).unwrap(),
            V1ReconcileOutcome::Unchanged
        );
        let HandoffState::Present(after) = db.coordinator_handoff_state() else {
            panic!("expected a rebuilt rollback mirror");
        };
        assert!(!after.body.contains("expires soon"), "{}", after.body);
        assert!(!after.body.contains(&expiring), "{}", after.body);
        assert!(after.body.contains("still active"), "{}", after.body);
        assert!(after.body.contains(&permanent.id), "{}", after.body);
        assert_ne!(after.write_id, before.write_id);
        assert_eq!(
            db.get_metadata(LAST_V2_MIRROR_WRITE_ID_KEY).unwrap().as_deref(),
            Some(after.write_id.as_str())
        );

        assert_eq!(
            db.reconcile_v1_handoff_if_needed(NOW + 11).unwrap(),
            V1ReconcileOutcome::Unchanged
        );
        let HandoffState::Present(second_read) = db.coordinator_handoff_state() else {
            panic!("expected the rebuilt rollback mirror to remain present");
        };
        assert_eq!(second_read.write_id, after.write_id);
    }

    #[test]
    fn expiring_the_last_fact_removes_the_rollback_mirror_on_structured_read() {
        let db = open_db();
        add_expiring(&db, "expires soon");
        assert!(matches!(db.coordinator_handoff_state(), HandoffState::Present(_)));

        assert_eq!(
            db.reconcile_v1_handoff_if_needed(NOW + 11).unwrap(),
            V1ReconcileOutcome::Unchanged
        );
        assert!(matches!(db.coordinator_handoff_state(), HandoffState::Missing));
        assert_eq!(
            db.get_metadata(LAST_V2_MIRROR_WRITE_ID_KEY).unwrap().as_deref(),
            Some(EMPTY_MIRROR_SENTINEL)
        );
    }

    #[test]
    fn rollback_mirror_uses_the_shared_fact_view_formatter_for_stale_markers() {
        let db = open_db();
        let old = add_fact(&db, SharedFactKind::WorldFact, "old fact", "main", "tok-1", None, NOW);
        add_fact(
            &db,
            SharedFactKind::WorldFact,
            "new fact",
            "main",
            "tok-1",
            None,
            NOW + SHARED_FACTS_REVIEW_AGE_SECS,
        );

        let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
            panic!("expected a rollback mirror");
        };
        let old_line = old
            .to_view(NOW + SHARED_FACTS_REVIEW_AGE_SECS)
            .format_line_with(boss_engine_utils::iso8601::format_epoch_iso8601);
        assert!(old_line.contains("14d+ old — remove or update if obsolete"));
        assert!(mirror.body.contains(&old_line), "{}", mirror.body);
    }

    #[test]
    fn unreadable_main_reset_notes_are_marked_in_the_rollback_mirror() {
        let db = open_db();
        add_fact(&db, SharedFactKind::WorldFact, "first fact", "main", "tok-1", None, NOW);
        db.set_metadata(MAIN_WORKING_NOTES_KEY, "{not valid json").unwrap();
        add_fact(
            &db,
            SharedFactKind::WorldFact,
            "second fact",
            "main",
            "tok-1",
            None,
            NOW + 1,
        );

        let HandoffState::Present(mirror) = db.coordinator_handoff_state() else {
            panic!("expected a rollback mirror");
        };
        assert!(
            mirror
                .body
                .contains("## Session notes (main)\nsession notes unreadable:"),
            "{}",
            mirror.body
        );
        assert!(mirror.body.contains("not valid JSON"), "{}", mirror.body);
        assert!(mirror.body.contains("first fact"), "{}", mirror.body);
        assert!(mirror.body.contains("second fact"), "{}", mirror.body);
    }

    #[test]
    fn caps_soft_warning_cas_reminder_expiry_and_14_day_marker() {
        let db = open_db();
        // Mandatory expires_at on reminder.
        assert!(
            db.add_shared_fact(AddSharedFactInput {
                kind: SharedFactKind::Reminder,
                product_id: None,
                body: "missing expiry",
                writer_instance_id: "main",
                writer_spawn_token: "tok-1",
                expires_at: None,
                now_epoch_secs: NOW,
            })
            .is_err()
        );
        // Per-entry 768 B cap.
        assert!(
            db.add_shared_fact(AddSharedFactInput {
                kind: SharedFactKind::WorldFact,
                product_id: None,
                body: &"b".repeat(MAX_SHARED_FACT_BODY_BYTES + 1),
                writer_instance_id: "main",
                writer_spawn_token: "tok-1",
                expires_at: None,
                now_epoch_secs: NOW,
            })
            .is_err()
        );

        // Fill to 64 entries: warning starts at 48 with 5 oldest undated, hard cap refuses 65th.
        let mut saw_warning = false;
        let mut first_id = String::new();
        for i in 0..MAX_ACTIVE_SHARED_FACTS {
            match db
                .add_shared_fact(AddSharedFactInput {
                    kind: SharedFactKind::WorldFact,
                    product_id: None,
                    body: &format!("fact #{i}"),
                    writer_instance_id: "main",
                    writer_spawn_token: "tok-1",
                    expires_at: None,
                    now_epoch_secs: NOW + i as i64,
                })
                .unwrap()
            {
                SharedFactWriteOutcome::Written {
                    fact,
                    soft_warning_oldest,
                    ..
                } => {
                    if i == 0 {
                        first_id = fact.id.clone();
                    }
                    if i + 1 == SHARED_FACTS_SOFT_COUNT {
                        saw_warning = true;
                        assert_eq!(soft_warning_oldest.len(), 5);
                        assert_eq!(soft_warning_oldest[0].body, "fact #0");
                    }
                }
                other => panic!("unexpected outcome at {i}: {other:?}"),
            }
        }
        assert!(saw_warning);
        match db
            .add_shared_fact(AddSharedFactInput {
                kind: SharedFactKind::WorldFact,
                product_id: None,
                body: "overflow entry",
                writer_instance_id: "main",
                writer_spawn_token: "tok-1",
                expires_at: None,
                now_epoch_secs: NOW + 100,
            })
            .unwrap()
        {
            SharedFactWriteOutcome::CapExceeded {
                active_count,
                oldest_entries,
                ..
            } => {
                assert_eq!(active_count, MAX_ACTIVE_SHARED_FACTS);
                assert_eq!(oldest_entries[0].id, first_id);
            }
            other => panic!("expected CapExceeded, got {other:?}"),
        }

        // Size-neutral update succeeds even at 100% entry cap, while stale revision conflicts.
        let conflict = db
            .update_shared_fact(UpdateSharedFactInput {
                id: &first_id,
                expected_revision: Some(99),
                body: Some("fact #0"),
                expires_at: None,
                clear_expiry: false,
                writer_instance_id: "device:phone",
                writer_spawn_token: "tok-phone",
                now_epoch_secs: NOW + 101,
            })
            .unwrap();
        assert!(matches!(conflict, SharedFactWriteOutcome::Conflict { .. }));

        let updated = db
            .update_shared_fact(UpdateSharedFactInput {
                id: &first_id,
                expected_revision: Some(1),
                body: Some("edit #0"),
                expires_at: None,
                clear_expiry: false,
                writer_instance_id: "device:phone",
                writer_spawn_token: "tok-phone",
                now_epoch_secs: NOW + 102,
            })
            .unwrap();
        let SharedFactWriteOutcome::Written { fact, .. } = updated else {
            panic!("expected Written, got {updated:?}");
        };
        assert_eq!(fact.revision, 2);
        assert!(fact.is_stale_undated_at(NOW + 102 + SHARED_FACTS_REVIEW_AGE_SECS));
        assert!(!fact.is_stale_undated_at(NOW + 102 + SHARED_FACTS_REVIEW_AGE_SECS - 1));
    }

    #[test]
    fn retire_legacy_requires_active_fact_unless_confirm_empty() {
        let db = open_db();
        db.set_coordinator_handoff("legacy note", "tok-0", NOW).unwrap();
        let refused = db.retire_legacy_handoff("main", "tok-1", false, NOW + 1).unwrap();
        assert!(matches!(refused, RetireLegacyOutcome::RefusedEmpty { .. }));
        let confirmed = db.retire_legacy_handoff("main", "tok-1", true, NOW + 2).unwrap();
        assert!(matches!(
            confirmed,
            RetireLegacyOutcome::Retired {
                active_fact_count: 0,
                ..
            }
        ));
        let repeat = db.retire_legacy_handoff("main", "tok-1", false, NOW + 3).unwrap();
        assert!(matches!(repeat, RetireLegacyOutcome::AlreadyRetired { .. }));
    }

    #[test]
    fn causal_cursor_skips_self_echo_without_skipping_intervening_sibling_write() {
        let db = open_db();
        db.seed_coordinator_fact_cursor("main", "tok-m", 0, "", NOW).unwrap();
        let phone_fact = add_fact(
            &db,
            SharedFactKind::WorldFact,
            "from phone",
            "device:p",
            "tok-p",
            None,
            NOW + 1,
        );
        let main_fact = add_fact(
            &db,
            SharedFactKind::Decision,
            "from main",
            "main",
            "tok-m",
            None,
            NOW + 2,
        );
        assert_eq!(phone_fact.updated_seq, 1);
        assert_eq!(main_fact.updated_seq, 2);
        // main's cursor stayed at 0 because phone wrote seq 1 between 0 and 2.
        let cursor = db.coordinator_fact_cursor("main", "tok-m").unwrap().unwrap();
        assert_eq!(cursor.last_seen_seq, 0);
        let delta = db
            .pending_structured_handoff_delta("main", "tok-m", NOW + 3)
            .unwrap()
            .unwrap();
        assert_eq!(delta.changed_facts.len(), 1);
        assert_eq!(delta.changed_facts[0].id, phone_fact.id);
    }
}
