//! What ends a progression run's cooldown early, and the one-off reset of the
//! calibrated cooldown value that predates it.
//!
//! The cooldown in [`crate::progression_candidates`] is a *fallback*: how long
//! an item waits for progression to look again when nothing has happened. Two
//! events make the wait pointless, so a run that has one is no longer holding
//! its item in cooldown, and the item is a candidate again at the next sweep
//! (still subject to every other clause, the live-work exclusion included):
//!
//! - **A filed action reached a terminal state.** The run created a revision or
//!   a prerequisite (`tasks.created_via = 'progression:<run id>'`) and that task
//!   is now done (merged or completed), archived, deleted, or failed
//!   (`blocked: worker_failed`). Whether the fix worked is the next run's
//!   question; waiting out a timer for it only delays the answer.
//! - **The owner answered the run's question.** The answer is on the item's
//!   brief and in the next run's packet, and nothing else acts on it.
//!
//! Events are read from existing rows. Terminal actions filed by any run on
//! the item release cooldowns evaluated before that event.
use crate::*;

/// SQL for "progression run `run` of item `item` has an event that ends its
/// cooldown early". `run` and `item` are aliases of the caller's execution and
/// task rows. Callers put it after the cheap time comparison, so it is only
/// evaluated for runs that are still inside their cooldown. The filed tasks
/// are found from the item's progression runs through
/// `tasks_progression_created_via_idx`; without it each run walks every
/// task. The redundant `LIKE` term is the index's own condition, which lets
/// the planner use it.
pub(crate) fn run_ended_early_sql(run: &str, item: &str) -> String {
    let prefix = boss_protocol::CREATED_VIA_PROGRESSION_PREFIX;
    let rebase = boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX;
    format!(
        "(EXISTS (SELECT 1 FROM operator_questions oq
                  WHERE oq.work_item_id = {item}.id AND oq.execution_id = {run}.id AND oq.status = 'answered')
          OR EXISTS (SELECT 1 FROM operator_question_links l
                     WHERE l.work_item_id = {item}.id AND l.execution_id = {run}.id AND l.status = 'answered')
          OR EXISTS (SELECT 1 FROM work_executions filer
                     CROSS JOIN tasks filed INDEXED BY tasks_progression_created_via_idx
                       ON filed.created_via IN ('{prefix}' || filer.id, '{rebase}' || filer.id)
                      AND filed.created_via LIKE '{prefix}%'
                     WHERE filer.work_item_id = {item}.id AND filer.kind = 'progression'
                       AND (filer.id = {run}.id OR
                            MAX(COALESCE(CAST(filed.deleted_at AS INTEGER), 0),
                                COALESCE((SELECT MAX(CAST(event.changed_at AS INTEGER))
                                          FROM task_status_audit event WHERE event.work_item_id = filed.id
                                            AND ((event.property = 'status' AND event.new_value IN ('done', 'archived', 'blocked'))
                                              OR (event.property = 'blocked_reason' AND event.new_value = 'worker_failed'))), 0))
                              > COALESCE(CAST({run}.finished_at AS INTEGER), CAST({run}.created_at AS INTEGER)))
                       AND (filed.deleted_at IS NOT NULL
                            OR filed.status IN ('done', 'archived')
                            OR (filed.status = 'blocked' AND filed.blocked_reason = 'worker_failed'))))"
    )
}

/// The owner answered a question a progression run asked: waive the stuck-age
/// grace once, so the item is a candidate at the next sweep instead of two hours
/// after the answer moved it back to review. Questions asked by anything else
/// are the owner's decision for that worker, not a prompt for progression.
pub(crate) fn waive_grace_after_answer(
    tx: &rusqlite::Transaction<'_>,
    item_id: &str,
    asking_execution_id: &str,
) -> Result<()> {
    let kind: Option<String> = tx
        .query_row(
            "SELECT kind FROM work_executions WHERE id = ?1",
            [asking_execution_id],
            |row| row.get(0),
        )
        .optional()?;
    if kind.as_deref() == Some(ExecutionKind::Progression.as_str()) {
        tx.execute(
            // Stamped by SQLite when the statement runs, like every other waiver,
            // so it is never earlier than the ledger rows the answer just wrote.
            "UPDATE tasks SET progression_grace_waived_at = strftime('%s','now')
             WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
            params![item_id],
        )?;
    }
    Ok(())
}
