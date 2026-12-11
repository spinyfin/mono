//! The shared filing boundary for `work_attention_items`.
//!
//! Every producer that raises an operator-visible signal passes through one
//! of the helpers here, so two invariants hold no matter which filer is
//! used:
//!
//! 1. **A kind with no declared lifecycle is surfaced.**
//!    [`warn_if_lifecycle_undeclared`] runs on every filing path — the
//!    work-item upsert, the execution-scoped `create_attention_item` /
//!    `insert_attention_item_row` (which `finish_execution_run` also routes
//!    through), and the bespoke raw-INSERT helpers for `repo_unresolved` /
//!    `revision_archived`. The original defect was that raising went through
//!    shared plumbing while lowering was left to each producer to remember;
//!    a guard wired into only one of the filers would reproduce it in
//!    miniature.
//! 2. **A re-raise onto an already-open row is stamped.**
//!    [`reraise_open_work_item_attention`] and
//!    [`reraise_open_execution_attention`] are the dedup half of the
//!    "one open row per (scope, kind)" contract every filer implements, and
//!    they refresh `last_raised_at` while they are there. See
//!    [`crate::attention_reconcile`] for why the reconciler must
//!    compare its evidence against that column rather than `created_at`.

use super::*;

/// Emit a trace warning when an attention `kind` has no entry in
/// [`boss_engine_storage_values::attention_lifecycle::ATTENTION_LIFECYCLES`].
///
/// The original defect was structural, not local: raising a signal went
/// through shared, well-tested plumbing while lowering it was left to each
/// producer to remember, so kinds added later simply never got a resolution
/// path and could be raised but never lowered. The registry is the fix; this
/// is its enforcement at the filing boundary. Deliberately a warning rather
/// than an error — refusing to file would trade an un-clearable signal for a
/// missing one, which is strictly worse — and deliberately not a `panic!`,
/// since callers file attentions on best-effort paths that must not abort.
///
/// This is also the only check that catches a *wholly new* kind constant:
/// `declare_attention_kinds!` only sees the rows declared to it, so a
/// standalone constant declared elsewhere is invisible to the compile-time
/// registry. This warning is the backstop that surfaces it when it is filed.
pub fn warn_if_lifecycle_undeclared(kind: &str) {
    if boss_engine_storage_values::attention_lifecycle::lifecycle_for(kind).is_none() {
        tracing::warn!(
            attention_kind = kind,
            "attention filed with no declared lifecycle — add an entry to \
             boss_engine_storage_values::attention_lifecycle::ATTENTION_LIFECYCLES saying what lowers it (ClearedBy::HumanDecision \
             is a valid answer; leaving it undeclared means it can never be lowered automatically)",
        );
    }
}

/// Record that an already-`open` attention row's condition tripped again.
///
/// Every filer deduplicates onto the open row rather than inserting a
/// second one, which is the right UI behaviour — an operator wants one
/// entry per live condition, not one per occurrence. But it means
/// `created_at` records the *first* occurrence forever, and the reconciler's
/// "evidence must postdate the signal" rule would then accept evidence that
/// predates the current occurrence. Concretely for
/// `remote_lease_reconcile::REMOTE_WORKER_DIED_ATTENTION_KIND`: the remote
/// worker dies (t0); a redispatch starts a replacement run (t1); the
/// replacement worker dies too (t2), deduplicating onto the same open row —
/// and a sweep anchored on t0 accepts the t1 run start and resolves a signal
/// whose condition is true right now.
///
/// Stamping a separate `last_raised_at` (rather than mutating `created_at`)
/// keeps the "open since" fact the surfaces already show intact, while
/// giving the reconciler the occurrence timestamp it actually needs.
fn stamp_attention_reraise(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE work_attention_items SET last_raised_at = ?2 WHERE id = ?1",
        params![id, now_string()],
    )?;
    Ok(())
}

/// The id of the open `kind` row for `work_item_id`, stamping its re-raise,
/// or `None` when there is none and the caller should insert.
///
/// Callers must run [`warn_if_lifecycle_undeclared`] themselves before
/// inserting; this helper is only the dedup lookup.
pub fn reraise_open_work_item_attention(conn: &Connection, work_item_id: &str, kind: &str) -> Result<Option<String>> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM work_attention_items
             WHERE work_item_id = ?1 AND kind = ?2 AND status = 'open'
             ORDER BY created_at ASC, id ASC
             LIMIT 1",
            params![work_item_id, kind],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = &existing {
        stamp_attention_reraise(conn, id)?;
    }
    Ok(existing)
}

/// The execution-scoped counterpart of [`reraise_open_work_item_attention`].
/// Used by the nudge breaker, whose dedup check is "does this execution
/// already have a non-resolved item of this kind".
pub fn reraise_open_execution_attention(conn: &Connection, execution_id: &str, kind: &str) -> Result<Option<String>> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM work_attention_items
             WHERE execution_id = ?1 AND kind = ?2 AND status != 'resolved'
             ORDER BY created_at ASC, id ASC
             LIMIT 1",
            params![execution_id, kind],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = &existing {
        stamp_attention_reraise(conn, id)?;
    }
    Ok(existing)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Stamp a re-raise onto the open work-item-scoped `kind` item for
    /// `work_item_id`, returning its id when one existed.
    pub fn reraise_open_work_item_attention(&self, work_item_id: &str, kind: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        reraise_open_work_item_attention(&conn, work_item_id, kind)
    }

    /// Stamp a re-raise onto the open execution-scoped `kind` item for
    /// `execution_id`, returning its id when one existed.
    ///
    /// The nudge breaker files at most one item per execution per kind and
    /// silently skips filing when one is already open; calling this instead
    /// of a bare "is one already open?" read is what keeps the reconciler's
    /// evidence rule honest for a breaker that trips repeatedly on the same
    /// execution. See [`reraise_open_execution_attention`].
    pub fn reraise_open_execution_attention(&self, execution_id: &str, kind: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        reraise_open_execution_attention(&conn, execution_id, kind)
    }

    /// Create the open execution-scoped `kind` item, or refresh the title and
    /// body of the existing one. Teardown inspect verdicts and archived-variant
    /// restage notes accumulate distinct tips on a single HumanDecision item.
    pub fn upsert_execution_attention(
        &self,
        execution_id: &str,
        kind: &str,
        title: &str,
        body_markdown: &str,
    ) -> Result<String> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id = upsert_execution_attention_in_tx(&tx, execution_id, kind, title, body_markdown)?;
        tx.commit()?;
        Ok(id)
    }
}

/// File an execution attention atomically with the state that requires it.
pub(crate) fn upsert_execution_attention_in_tx(
    conn: &Connection,
    execution_id: &str,
    kind: &str,
    title: &str,
    body_markdown: &str,
) -> Result<String> {
    warn_if_lifecycle_undeclared(kind);
    ensure_execution_exists(conn, execution_id)?;
    let id = if let Some(id) = reraise_open_execution_attention(conn, execution_id, kind)? {
        conn.execute(
            "UPDATE work_attention_items SET title = ?2, body_markdown = ?3 WHERE id = ?1",
            params![id, title, body_markdown],
        )?;
        id
    } else {
        let id = next_id("attn");
        let now = now_string();
        conn.execute(
            "INSERT INTO work_attention_items (
                    id, execution_id, work_item_id, kind, status, title, body_markdown, created_at,
                    resolved_at, last_raised_at
                 ) VALUES (?1, ?2, NULL, ?3, 'open', ?4, ?5, ?6, NULL, ?6)",
            params![id, execution_id, kind, title, body_markdown, now],
        )?;
        id
    };
    if kind == boss_engine_storage_values::attention_kinds::PRESERVED_WORK_ARCHIVED_ATTENTION_KIND
        || kind == boss_engine_storage_values::attention_kinds::PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND
    {
        // Archive references may now exist; closed-chain cleanup looks for them.
        conn.execute(
            "UPDATE execution_bookmarks SET archive_cleanup_pending = 1 WHERE execution_id = ?1",
            [execution_id],
        )?;
    }
    Ok(id)
}
