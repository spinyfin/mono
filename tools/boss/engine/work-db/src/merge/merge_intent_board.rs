//! Presentation of standing merge requests; never used to grant merge readiness.
use anyhow::Result;
use boss_protocol::{ExecutionKind, Task, TaskKind, TaskStatus};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// Projection-only queue state. It is never persisted or sent to GitHub.
pub(crate) const REQUESTED: &str = "merge_requested";

/// Metadata mirror of the runtime running-repair card switch.
const RUNNING_REPAIR_CARDS_SWITCH: &str = "merge_running_repair_cards";

fn switch_on(conn: &Connection, key: &str) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn holds_lane(status: &TaskStatus, active: bool) -> bool {
    active && !status.is_terminal()
}

/// `halted` is a parked repair or one whose dispatch failed. Nothing is running
/// it, whatever its status says, so it keeps its own card and its banner.
pub(crate) fn is_halted(task: &Task) -> bool {
    task.dispatch_failed_reason.is_some() || task.is_parked()
}

/// A revision parked strictly on an unresolved dependency gate. Unlike failed,
/// parked, or owner-blocked revisions, it is queued behind a prerequisite and
/// stays folded under an active parent merge request without becoming runnable.
pub(crate) fn is_waiting_on_dependency(status: &TaskStatus, blocked_reason: Option<&str>) -> bool {
    *status == TaskStatus::Blocked && blocked_reason == Some("dependency")
}

pub(crate) fn is_running_repair(
    kind: &TaskKind,
    status: &TaskStatus,
    blocked_reason: Option<&str>,
    source: &str,
    halted: bool,
) -> bool {
    !halted
        && *kind == TaskKind::Revision
        && (matches!(status, TaskStatus::Todo | TaskStatus::Active) || is_waiting_on_dependency(status, blocked_reason))
        && (source.starts_with(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX)
            || source.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX)
            || super::merge_intent::is_automatic_pr_review_revision_source(source))
}

fn is_grouped_repair(task: &Task) -> bool {
    is_running_repair(
        &task.kind,
        &task.status,
        task.blocked_reason.as_deref(),
        &task.created_via,
        is_halted(task) || task.operator_question.is_some(),
    )
}

/// Whether a repair under a standing request is drawn on the original card
/// rather than on its own. A queued repair is; one with a running worker shows
/// in Doing like any other running revision.
pub(crate) fn folds_repair(conn: &Connection, revision_id: &str) -> Result<bool> {
    Ok(!(switch_on(conn, RUNNING_REPAIR_CARDS_SWITCH)? && has_running_worker(conn, revision_id)?))
}

/// Whether this kind of execution writes code. Review, answer, automation and
/// progression executions do not, so they never count as a repair's worker.
pub(crate) fn is_coding_execution(kind: &ExecutionKind) -> bool {
    match kind {
        ExecutionKind::ChoreImplementation
        | ExecutionKind::CiRemediation
        | ExecutionKind::ConflictResolution
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::ProductDesign
        | ExecutionKind::ProjectDesign
        | ExecutionKind::RevisionImplementation
        | ExecutionKind::TaskImplementation => true,
        ExecutionKind::AnswerAgent
        | ExecutionKind::AutomationTriage
        | ExecutionKind::PrReview
        | ExecutionKind::PrReviewGuide
        | ExecutionKind::Progression => false,
    }
}

/// A worker is writing code for this item: a live execution of a coding kind
/// whose latest run has not exited. A dead worker's execution can outlive its
/// run until it is reconciled, and must not hold a card in Doing meanwhile.
pub(crate) fn has_running_worker(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let Some(execution) = crate::query_live_execution_for_work_item(conn, work_item_id)? else {
        return Ok(false);
    };
    if !is_coding_execution(&execution.kind) {
        return Ok(false);
    }
    let run_status: Option<String> = conn
        .query_row(
            "SELECT status FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
            [&execution.id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!run_status.is_some_and(|status| crate::navigator_projection::RUN_EXITED.contains(&status.as_str())))
}

fn lane_holders<'a>(tasks: &'a [Task], chores: &'a [Task]) -> HashSet<&'a str> {
    tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| holds_lane(&task.status, task.merge_intent.as_ref().is_some_and(|i| i.is_active())))
        .map(|task| task.id.as_str())
        .collect()
}

/// Family reads already contain the parent, including single-item replies and
/// runtime patches. Missing parents never cause an orphan revision to disappear.
pub(crate) fn fold_repairs(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) {
    let parents: HashSet<String> = lane_holders(tasks, chores).into_iter().map(str::to_owned).collect();
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if is_grouped_repair(task) && task.parent_task_id.as_ref().is_some_and(|id| parents.contains(id)) {
            task.board_folded_revision = folds_repair(conn, &task.id).unwrap_or_else(|err| {
                tracing::warn!(?err, task_id = %task.id, "repair card placement lookup failed; folding");
                true
            });
        }
    }
}

/// The repair each original card's "Show running revision" leads to, keyed by
/// the original. Folded or not, a repair under a standing request belongs to it.
pub(crate) fn running_repairs(tasks: &[Task], chores: &[Task]) -> HashMap<String, String> {
    let parents = lane_holders(tasks, chores);
    let mut repairs: Vec<&Task> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| is_grouped_repair(task))
        .collect();
    // Prefer a repair with its own card, then an active writer to a queued one,
    // then a runnable todo repair to a dependency-waiting one, with stable
    // FIFO ordering across board snapshots and single-item reads.
    repairs.sort_by_key(|task| {
        (
            task.board_folded_revision,
            task.status != TaskStatus::Active,
            task.status == TaskStatus::Blocked,
            task.revision_seq,
            &task.id,
        )
    });
    let mut by_parent = HashMap::new();
    for repair in repairs {
        if let Some(parent) = &repair.parent_task_id
            && parents.contains(parent.as_str())
        {
            by_parent.entry(parent.clone()).or_insert_with(|| repair.id.clone());
        }
    }
    by_parent
}

#[work_db_boundary::instrument]
impl crate::WorkDb {
    /// Mirror the runtime switch for whether a running repair has its own
    /// Doing card.
    pub fn set_merge_running_repair_cards(&self, value: bool) -> Result<()> {
        self.set_merge_board_switch(RUNNING_REPAIR_CARDS_SWITCH, value)
    }

    fn set_merge_board_switch(&self, key: &str, value: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = switch_on(&tx, key)? != value;
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key.to_owned(), value.to_string()],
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
                    "INSERT INTO board_changes(item_id, source) VALUES (?1, ?2)",
                    [id.as_str(), key],
                )?;
                crate::board_notifications::stage_task_board_change(&mut pending, &tx, &id)?;
            }
        }
        crate::commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}
