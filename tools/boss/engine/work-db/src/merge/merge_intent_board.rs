//! Presentation of standing merge requests; never used to grant merge readiness.
use anyhow::Result;
use boss_protocol::{Task, TaskKind, TaskStatus};
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashSet;

/// Projection-only queue state. It is never persisted or sent to GitHub.
pub(crate) const REQUESTED: &str = "merge_requested";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = 'merge_intent_board'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn holds_lane(status: &TaskStatus, active: bool) -> bool {
    active && !status.is_terminal()
}

/// `halted` is a parked repair or one whose dispatch failed. Both are stored as
/// `todo` but nothing is running, so they keep their own card and its banner.
/// A revision that is parked or whose dispatch failed: nothing is running it,
/// whatever its status says.
pub(crate) fn is_halted(task: &Task) -> bool {
    task.dispatch_failed_reason.is_some() || task.is_parked()
}

pub(crate) fn is_running_repair(kind: &TaskKind, status: &TaskStatus, source: &str, halted: bool) -> bool {
    !halted
        && *kind == TaskKind::Revision
        && matches!(status, TaskStatus::Todo | TaskStatus::Active)
        && (source.starts_with(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX)
            || source.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX)
            || super::merge_intent::is_automatic_pr_review_revision_source(source))
}

/// Family reads already contain the parent, including single-item replies and
/// runtime patches. Missing parents never cause an orphan revision to disappear.
pub(crate) fn fold_repairs(tasks: &mut [Task], chores: &mut [Task]) {
    let parents: HashSet<String> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| holds_lane(&task.status, task.merge_intent.as_ref().is_some_and(|i| i.is_active())))
        .map(|task| task.id.clone())
        .collect();
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if is_running_repair(&task.kind, &task.status, &task.created_via, is_halted(task))
            && task.parent_task_id.as_ref().is_some_and(|id| parents.contains(id))
        {
            task.board_folded_revision = true;
        }
    }
}

#[work_db_boundary::instrument]
impl crate::WorkDb {
    /// Mirror the runtime switch and invalidate affected card families so cached
    /// boards change lanes and folding without waiting for another PR event.
    pub fn set_merge_intent_board(&self, value: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = enabled(&tx)? != value;
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES ('merge_intent_board', ?1)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [value.to_string()],
        )?;
        let mut pending = crate::PendingEvents::new();
        if changed {
            let ids = {
                let mut stmt =
                    tx.prepare("SELECT work_item_id FROM merge_intents WHERE status = 'active' AND on_card = 1")?;
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for id in ids {
                tx.execute(
                    "INSERT INTO board_changes(item_id, source) VALUES (?1, 'merge_intent_board')",
                    [&id],
                )?;
                crate::board_notifications::stage_task_board_change(&mut pending, &tx, &id)?;
            }
        }
        crate::commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}
