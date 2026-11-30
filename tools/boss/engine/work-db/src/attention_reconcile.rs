//! Generic resolution pass for raised-but-never-lowered failure signals.
//!
//! Implements the automatic half of [`boss_engine_storage_values::attention_lifecycle`]: for every
//! attention kind that declares a [`ClearedBy`] variant the engine can prove,
//! resolve the open items whose evidence has since arrived, and clear the
//! `tasks.dispatch_failed_*` stamp behind the kanban card's
//! "Failed to start — …" banner on the same basis.
//!
//! Two invariants shape every query here:
//!
//! 1. **Evidence must postdate the signal's most recent occurrence.** A run
//!    that started before the condition last tripped says nothing about it.
//!    Every `EXISTS` clause compares the evidence timestamp against
//!    [`ATTENTION_RAISED_AT`] — `last_raised_at`, not `created_at`, because
//!    every filer dedups a re-raise onto the open row and would otherwise
//!    leave the reference point frozen at the first trip. So an item that is
//!    genuinely still broken accrues no evidence and stays open indefinitely,
//!    which is the point. Evidence must also not be the failure itself: see
//!    [`execution_kind_completed_evidence`].
//! 2. **Resolution never deletes.** Rows are stamped `status = 'resolved'`
//!    with a `resolved_at`; the dispatch columns are nulled but the failure
//!    remains in the dispatch-event log and the execution's own history.
//!
//! All timestamp columns in this schema are epoch-seconds-as-text
//! (`audit_misc::now_string`), so `CAST(… AS INTEGER)` comparisons are exact
//! rather than lexicographic.

use anyhow::Result;
use rusqlite::{Connection, params};

use boss_engine_storage_values::attention_lifecycle::{AttentionLifecycle, ClearedBy, automatically_cleared};

use super::WorkDb;
use super::audit_misc::now_string;

/// Per-pass tally from [`WorkDb::reconcile_stale_attention_signals`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AttentionReconcileOutcome {
    /// Attention items moved from `open` to `resolved` because their
    /// declared clearing evidence arrived.
    pub attentions_resolved: usize,
    /// Work items whose stale `dispatch_failed_*` stamp (the card's red
    /// "Failed to start" banner) was cleared because a run has since
    /// started for them.
    pub dispatch_banners_cleared: usize,
}

impl AttentionReconcileOutcome {
    /// Whether the pass did anything worth logging.
    pub fn is_empty(&self) -> bool {
        self.attentions_resolved == 0 && self.dispatch_banners_cleared == 0
    }
}

/// The work item an attention row is about, whichever way it is scoped.
///
/// `work_attention_items` has a `CHECK` constraint enforcing exactly one of
/// `execution_id` / `work_item_id`, and both scopes are in live use — the
/// sweeps file work-item-scoped rows, the completion handlers file
/// execution-scoped ones. Both need the same evidence lookup, so every query
/// below resolves through this expression rather than handling one scope and
/// silently ignoring the other (which is how half the kinds would have kept
/// leaking).
const ATTENTION_WORK_ITEM: &str = "COALESCE(
     work_attention_items.work_item_id,
     (SELECT we.work_item_id FROM work_executions we WHERE we.id = work_attention_items.execution_id)
 )";

/// When the condition an open attention row describes was most recently
/// observed — the reference point every evidence clause compares against.
///
/// Deliberately **not** `created_at`. Every filer deduplicates a re-raise
/// onto the already-`open` row rather than inserting a second one (see
/// `boss_engine::reraise_open_work_item_attention`), which is the right UI
/// behaviour but freezes `created_at` at the *first* occurrence. Comparing
/// evidence against that would clear a live signal with pre-occurrence proof:
/// the pane dies (t0); the orphan sweep redispatches and a run starts (t1);
/// the replacement pane dies too (t2) and no new row is written — and a
/// sweep anchored on t0 accepts the t1 run start and resolves an attention
/// whose condition is true right now. The repeated die/redispatch/die cycle
/// is exactly the case an operator most needs to keep seeing.
///
/// `COALESCE` because the column is nullable: rows written before the
/// migration (and any test fixture that inserts the row directly) fall back
/// to `created_at`, which is precisely their re-raise-free semantics.
const ATTENTION_RAISED_AT: &str = "COALESCE(work_attention_items.last_raised_at, work_attention_items.created_at)";

/// SQL predicate (over aliases `r` = work_runs, `e` = work_executions) that
/// is true only for a run that really started. A terminal pre-start failure
/// records a failed bookkeeping run stamped `started_at = now` although
/// nothing launched; its execution never got a real start (`started_at`
/// stays NULL), so it must not count as a run start.
const REAL_RUN_START: &str = "(r.started_at IS NOT NULL AND NOT (r.status = 'failed' AND e.started_at IS NULL))";

/// `EXISTS` clause for [`ClearedBy::WorkResumed`]: a run for the same work
/// item started at or after the attention was most recently raised.
///
/// The `>=` (rather than `>`) is deliberate. Timestamps have one-second
/// granularity, and a `WorkResumed` signal asserts that work is *not*
/// running; a run alive in the very second the signal was filed contradicts
/// it just as squarely as one a minute later. Requiring strict inequality
/// would leave a same-second signal stuck open forever, since `started_at`
/// never advances — reproducing the exact defect this pass exists to fix.
fn work_resumed_evidence() -> String {
    // Run insertion precedes spawn. A pane-spawn failure therefore needs a
    // completed spawn run, not merely another attempt (active or failed).
    // Other WorkResumed signals retain their run-start clearing contract,
    // including the generic self-exclusion: a later run of the *same*
    // execution does not clear those kinds. The retired
    // `question_resume_dispatch_failed` kind (no producer remains; rows from
    // earlier builds may persist) was filed against the resume that could
    // not start, so that execution's own later start is its clearing evidence.
    format!(
        "EXISTS (
             SELECT 1
             FROM work_runs r
             JOIN work_executions e ON e.id = r.execution_id
             WHERE e.work_item_id = {ATTENTION_WORK_ITEM}
               AND e.kind <> 'progression'
               AND {REAL_RUN_START}
               AND (work_attention_items.kind != 'pane_spawn_failed' OR r.status = 'completed')
               AND CAST(r.started_at AS INTEGER) >= CAST({ATTENTION_RAISED_AT} AS INTEGER)
               AND (
                    work_attention_items.kind = 'question_resume_dispatch_failed'
                    OR r.execution_id IS NOT work_attention_items.execution_id
               )
         )"
    )
}

/// `EXISTS` clause for [`ClearedBy::OwningExecutionTerminal`]: the execution
/// the attention is scoped to has reached a terminal status. Work-item-scoped
/// rows have no owning execution and never match.
fn owning_execution_terminal_evidence() -> &'static str {
    "work_attention_items.execution_id IS NOT NULL
     AND EXISTS (
         SELECT 1
         FROM work_executions we
         WHERE we.id = work_attention_items.execution_id
           AND we.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
     )"
}

/// `EXISTS` clause for [`ClearedBy::ExecutionKindCompleted`]: an execution of
/// that kind for the same work item reached `completed` at or after the
/// attention was most recently raised, **and is not the execution the
/// attention is about**. This also applies to
/// `pr_review_died_without_findings`: only another completed review can
/// supply clearing evidence.
///
/// The self-exclusion is load-bearing. Producers on this path routinely file
/// the attention from inside the very pass they are about and then mark that
/// execution `completed` moments later, so without the exclusion the
/// offending execution supplies its own clearing evidence and the signal
/// self-resolves on the first sweep — the exact failure this module exists to
/// prevent, dressed up as a rule. An execution-scoped row excludes its own
/// execution; a work-item-scoped row has no execution to exclude and the
/// clause is a no-op for it (`we.id IS NOT NULL` is always true).
fn execution_kind_completed_evidence() -> String {
    format!(
        "EXISTS (
             SELECT 1
             FROM work_executions we
             WHERE we.work_item_id = {ATTENTION_WORK_ITEM}
               AND we.kind = ?3
               AND we.status = 'completed'
               AND we.finished_at IS NOT NULL
               AND we.id IS NOT work_attention_items.execution_id
               AND CAST(we.finished_at AS INTEGER) >= CAST({ATTENTION_RAISED_AT} AS INTEGER)
         )"
    )
}

fn resolve_one_kind(conn: &Connection, now: &str, lifecycle: &AttentionLifecycle) -> Result<usize> {
    let rows = match &lifecycle.cleared_by {
        ClearedBy::WorkResumed => {
            let sql = format!(
                "UPDATE work_attention_items
                 SET status = 'resolved', resolved_at = ?1
                 WHERE status = 'open'
                   AND kind = ?2
                   AND {}",
                work_resumed_evidence()
            );
            conn.execute(&sql, params![now, lifecycle.kind])?
        }
        ClearedBy::ExecutionKindCompleted(execution_kind) => {
            let sql = format!(
                "UPDATE work_attention_items
                 SET status = 'resolved', resolved_at = ?1
                 WHERE status = 'open'
                   AND kind = ?2
                   AND {}",
                execution_kind_completed_evidence()
            );
            conn.execute(&sql, params![now, lifecycle.kind, execution_kind.as_str()])?
        }
        ClearedBy::WorkItemPrBound => {
            let sql = format!(
                "UPDATE work_attention_items SET status = 'resolved', resolved_at = ?1
                 WHERE status = 'open' AND kind = ?2
                 AND EXISTS (SELECT 1 FROM tasks t WHERE t.id = {ATTENTION_WORK_ITEM}
                             AND NULLIF(t.pr_url, '') IS NOT NULL)"
            );
            conn.execute(&sql, params![now, lifecycle.kind])?
        }
        ClearedBy::OwningExecutionTerminal => {
            let sql = format!(
                "UPDATE work_attention_items
                 SET status = 'resolved', resolved_at = ?1
                 WHERE status = 'open'
                   AND kind = ?2
                   AND {}",
                owning_execution_terminal_evidence()
            );
            conn.execute(&sql, params![now, lifecycle.kind])?
        }
        // `automatically_cleared()` never yields these; matched explicitly so
        // adding a variant is a compile error here rather than a silent no-op.
        ClearedBy::ProducerReconciles | ClearedBy::HumanDecision => 0,
    };
    Ok(rows)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Resolve every open attention item whose declared clearing evidence has
    /// arrived, and clear stale dispatch-failure banners on the same basis.
    ///
    /// Idempotent and cheap to re-run: each statement only matches rows still
    /// in the un-cleared state, so a pass with nothing to do is a handful of
    /// indexed no-op updates. Safe to run concurrently with the producers —
    /// a kind whose producer resolves it inline simply finds nothing left.
    ///
    /// This is the *backstop*, not a replacement for the inline resolves
    /// already on the producer paths (`finalize_pr_review_pass`,
    /// `dispatch_claimed_execution`, `request_execution_in_tx_with_live_check`).
    /// Those clear a signal the instant the condition ends, which is better
    /// UX; this catches everything they structurally cannot — a condition
    /// that ended while a previous engine process was running, or via a code
    /// path nobody thought to hook.
    pub fn reconcile_stale_attention_signals(&self) -> Result<AttentionReconcileOutcome> {
        let now = now_string();
        let mut outcome = AttentionReconcileOutcome::default();
        for lifecycle in automatically_cleared() {
            let resolved = {
                let conn = self.connect()?;
                let has_candidates: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM work_attention_items WHERE status = 'open' AND kind = ?1)",
                    [lifecycle.kind],
                    |row| row.get(0),
                )?;
                if has_candidates {
                    resolve_one_kind(&conn, &now, lifecycle)?
                } else {
                    0
                }
            };
            if resolved > 0 {
                tracing::info!(
                    kind = lifecycle.kind,
                    resolved,
                    cleared_by = ?lifecycle.cleared_by,
                    "attention reconcile: resolved stale attention items whose clearing evidence arrived",
                );
            }
            outcome.attentions_resolved += resolved;
        }
        outcome.dispatch_banners_cleared = {
            let conn = self.connect()?;
            clear_stale_dispatch_failures(&conn)?
        };
        Ok(outcome)
    }
}

/// Clear `tasks.dispatch_failed_reason` / `dispatch_failed_error` /
/// `dispatch_failed_at` for every work item that has since had a run start.
///
/// These columns are the sole source of the kanban card's red
/// "Failed to start — <reason>" banner (`WorkBoardCard.swift` reads
/// `task.dispatchFailedReason`; `WorkDispatchFailureBanner` renders it).
/// They are stamped by `bounce_dispatch_failed_to_backlog` when a pre-spawn
/// dispatch attempt is given up on, and the condition they assert is
/// precisely "the engine could not get an execution running for this item".
/// A run that started afterwards is the direct refutation.
///
/// `start_execution_run_on_host` performs the same clear inline, in the
/// transaction that flips the execution to `running`. This pass exists for
/// rows stamped before that inline clear existed, and for a start that
/// happened while a previous engine process was running.
///
/// Deliberately does **not** touch `tasks.updated_at`, matching the inline
/// clear. Clearing the stamp is bookkeeping about a failure that is already
/// over, not a state change an operator ordered, and `updated_at` is not
/// inert: `list_orphan_active_candidates` gates on
/// `CAST(t.updated_at AS INTEGER) < cutoff`, so bumping it here would push
/// the item's orphan-active detection out by a full `min_age_secs` window —
/// and would do so only on the sweep path, leaving the same logical
/// operation with two different row outcomes depending on which path ran.
fn clear_stale_dispatch_failures(conn: &Connection) -> Result<usize> {
    let mut rows = crate::task_status_audit::execute(
        conn,
        "clear_stale_dispatch_failures",
        "engine",
        &format!(
            "UPDATE tasks INDEXED BY tasks_dispatch_failed_idx
         SET dispatch_failed_reason = NULL,
             dispatch_failed_error  = NULL,
             dispatch_failed_at     = NULL
         WHERE dispatch_failed_reason IS NOT NULL
           AND dispatch_failed_at IS NOT NULL
           AND EXISTS (
               SELECT 1
               FROM work_runs r
               JOIN work_executions e ON e.id = r.execution_id
               WHERE e.work_item_id = tasks.id
                 AND e.kind <> 'progression'
                 AND {REAL_RUN_START}
                 AND CAST(r.started_at AS INTEGER) >= CAST(tasks.dispatch_failed_at AS INTEGER)
           )"
        ),
        [],
    )?;
    // Clear `no_eligible_host` once local dispatch quarantine is lifted and an
    // enabled host exists, provided the item is not still waiting on
    // `dispatch_failure_recovery_sweep` (i.e. not `todo`/`active` with
    // `autostart = 0`, and not `in_review` with a failed review batch awaiting
    // automatic recovery).
    let quarantine_active = super::local_worker_quarantine_store::work_item_is_quarantined_in(conn, "")?;
    if !quarantine_active {
        rows += crate::task_status_audit::execute(
            conn,
            "clear_stale_dispatch_failures_no_eligible_host",
            "engine",
            "UPDATE tasks INDEXED BY tasks_dispatch_failed_idx
             SET dispatch_failed_reason = NULL,
                 dispatch_failed_error  = NULL,
                 dispatch_failed_at     = NULL
             WHERE dispatch_failed_reason = 'no_eligible_host'
               AND EXISTS (SELECT 1 FROM hosts WHERE enabled = 1)
               AND NOT (status IN ('todo', 'active') AND autostart = 0)
               AND NOT (
                   status = 'in_review'
                   AND EXISTS (
                       SELECT 1 FROM pr_review_batches b
                       WHERE b.cycle_root_id = tasks.id AND b.status = 'failed'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM work_executions we
                       WHERE we.work_item_id = tasks.id
                         AND we.status IN ('ready', 'running', 'waiting_human', 'waiting_dependency')
                   )
               )",
            [],
        )?;
    }
    if rows > 0 {
        tracing::info!(
            cleared = rows,
            "attention reconcile: cleared stale dispatch-failure banners on work items that have since started a run or recovered",
        );
    }
    Ok(rows)
}
