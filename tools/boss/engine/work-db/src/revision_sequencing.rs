//! Ordering for explicit progression-agent `supersede-revision` rebase
//! replacements (`progression:rebase:*`) and wake-up helpers for
//! `waiting_dependency` revision writer executions on non-`todo` revision
//! tasks (`active` or restarted `in_review`).
//!
//! Automatic merge-conflict revisions (`merge-conflict:*`) do NOT use this
//! reordering path: they either absorb into an existing pending/running
//! revision on the PR or sequence FIFO behind the chain tail.
use super::*;

use boss_protocol::{CREATED_VIA_CONFLICT_RECOVERY_PREFIX, CREATED_VIA_PROGRESSION_REBASE_PREFIX};

/// Shared with dependency health: read-only runs never hold progression rebase fixes.
pub(crate) fn has_writer_sql(task_id: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM work_executions
         WHERE work_item_id = {task_id} AND status IN ('claimed', 'running', 'waiting_human')
           AND kind NOT IN ('pr_review', 'pr_review_guide', 'progression'))"
    )
}

pub(super) fn has_writer(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(conn.query_row(&format!("SELECT {}", has_writer_sql("?1")), [task_id], |row| row.get(0))?)
}

fn has_execution_in(conn: &Connection, task_id: &str, statuses: &str) -> Result<bool> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM work_executions
             WHERE work_item_id = ?1 AND kind = 'revision_implementation' AND status IN ({statuses}))"
        ),
        [task_id],
        |row| row.get(0),
    )?)
}

/// A writer execution waiting for dispatch, regardless of the task's status
/// (a restarted `in_review` revision keeps its status until it starts).
fn has_pending_writer(conn: &Connection, task_id: &str) -> Result<bool> {
    has_execution_in(conn, task_id, "'queued', 'ready', 'waiting_dependency'")
}

fn is_progression_rebase_revision(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND kind = 'revision'
         AND created_via LIKE ?2)",
        params![task_id, format!("{CREATED_VIA_PROGRESSION_REBASE_PREFIX}%")],
        |row| row.get(0),
    )?)
}

/// A progression rebase replacement still in flight: queued or running, or
/// waiting on its own prerequisites. A failed or parked replacement is not in
/// flight and must not strand work behind it.
pub(crate) fn rebase_in_flight_sql(task_id: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM tasks WHERE id = {task_id} AND deleted_at IS NULL
         AND (status IN ('todo', 'active')
              OR (status = 'blocked' AND blocked_reason = 'dependency')))"
    )
}

fn rebase_in_flight(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(
        conn.query_row(&format!("SELECT {}", rebase_in_flight_sql("?1")), [task_id], |row| {
            row.get(0)
        })?,
    )
}

/// Same-chain prerequisites of a progression `supersede-revision` rebase
/// represent writer exclusion; explicit prerequisites outside this PR retain
/// ordinary completion semantics.
pub(crate) fn progression_rebase_writer_gate(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
) -> Result<Option<bool>> {
    let source = query_task(conn, dependent_id)?.and_then(|task| {
        task.created_via
            .strip_prefix(CREATED_VIA_CONFLICT_RECOVERY_PREFIX)
            .map(str::to_owned)
    });
    let dependent_id = source.as_deref().unwrap_or(dependent_id);
    if chain_root(conn, dependent_id)? == prerequisite_id
        && query_task(conn, dependent_id)?.is_some_and(|task| {
            task.kind == TaskKind::Revision && task.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX)
        })
    {
        // A root may already be in review while its branch writer is live.
        // Its writer exclusion is independent of revision FIFO ordering.
        return Ok(Some(has_writer(conn, prerequisite_id)?));
    }
    if !is_progression_rebase_revision(conn, dependent_id)?
        || chain_root(conn, dependent_id)? != chain_root(conn, prerequisite_id)?
    {
        return Ok(None);
    }
    if prerequisite_id > dependent_id {
        return Ok(Some(rebase_in_flight(conn, prerequisite_id)?));
    }
    Ok(Some(has_writer(conn, prerequisite_id)?))
}

/// Outstanding newer progression `supersede-revision` rebases that
/// `work_item_id` must queue behind.
pub(crate) fn queued_behind_progression_rebases(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let Some(task) = query_task(conn, work_item_id)? else {
        return Ok(Vec::new());
    };
    if task.kind != TaskKind::Revision
        || !(task.status.can_still_change_pr() || has_pending_writer(conn, work_item_id)?)
        || has_writer(conn, work_item_id)?
    {
        return Ok(Vec::new());
    }
    let root_id = chain_root(conn, work_item_id)?;
    let mut members = collect_chain_revision_ids_including_deleted(conn, &root_id)?;
    members.sort();
    let mut gates = Vec::new();
    for id in members {
        if id.as_str() > work_item_id
            && is_progression_rebase_revision(conn, &id)?
            && query_task(conn, &id)?.is_some()
            && rebase_in_flight(conn, &id)?
        {
            gates.push(id);
        }
    }
    Ok(gates)
}

pub(super) fn prioritize_progression_rebase(
    pending: &mut PendingEvents,
    conn: &Connection,
    revision_id: &str,
    root_id: &str,
    now: &str,
) -> Result<()> {
    let mut members = collect_chain_revision_ids_including_deleted(conn, root_id)?;
    members.push(root_id.to_owned());
    for id in &members {
        if id == revision_id {
            continue;
        }
        if has_writer(conn, id)? {
            deps::insert_edge(conn, revision_id, id, RELATION_BLOCKS, now)?;
            continue;
        }
        let Some(task) = query_task(conn, id)? else { continue };
        let can_change = task.status.can_still_change_pr();
        if task.kind != TaskKind::Revision || !(can_change || has_pending_writer(conn, id)?) {
            continue;
        }
        deps::delete_edge(conn, revision_id, id, RELATION_BLOCKS)?;
        deps::insert_edge(conn, id, revision_id, RELATION_BLOCKS, now)?;
        if can_change && query_live_execution_for_work_item(conn, id)?.is_none() {
            maybe_engine_block_dependent(pending, conn, id, now)?;
        }
        let mut stmt = conn.prepare(
            "SELECT id FROM work_executions
             WHERE work_item_id = ?1 AND kind = 'revision_implementation'
               AND status IN ('queued', 'ready')",
        )?;
        let ids = stmt
            .query_map([id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for execution_id in ids {
            if let Some(demoted) = update_execution_status(conn, &execution_id, ExecutionStatus::WaitingDependency)? {
                stage_execution_status_changed(pending, &demoted);
            }
        }
    }
    maybe_engine_block_dependent(pending, conn, revision_id, now)?;
    Ok(())
}

/// Promote `waiting_dependency` writer executions whose dependency gate has
/// cleared back to `ready`. `maybe_engine_unblock_dependent` only wakes
/// `blocked` tasks and the stuck-execution sweep only looks at `todo` ones, so
/// a restarted `in_review` revision or a released/retried `active` writer that
/// waited behind a prerequisite while keeping its task status needs its own
/// wake-up. `task_ids` limits the scan; `None` scans every task.
pub(crate) fn promote_waiting_writers(
    pending: &mut PendingEvents,
    conn: &Connection,
    task_ids: Option<&[String]>,
) -> Result<Vec<String>> {
    // Waking a parked writer is upkeep. Parking cancels a revision's pending
    // executions, so a parked chain normally has none to wake; the predicate
    // keeps this listing correct for a stray row.
    let upkeep = super::parking::upkeep_eligible_task_sql("t");
    let mut stmt = conn.prepare(&format!(
        "SELECT we.id, we.work_item_id FROM work_executions we
         JOIN tasks t ON t.id = we.work_item_id
         WHERE we.status = 'waiting_dependency' AND we.kind = 'revision_implementation'
           AND t.kind = 'revision' AND t.deleted_at IS NULL
           AND t.status IN ('active', 'in_review')
           AND {upkeep}
         ORDER BY we.created_at ASC, we.id ASC",
    ))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut promoted = Vec::new();
    for (execution_id, work_item_id) in rows {
        if task_ids.is_some_and(|ids| !ids.contains(&work_item_id))
            || query_live_execution_for_work_item(conn, &work_item_id)?.is_some()
            || !deps::gating_prereqs_for(conn, &work_item_id)?.is_empty()
        {
            continue;
        }
        if let Some(ready) = update_execution_status(conn, &execution_id, ExecutionStatus::Ready)? {
            stage_execution_status_changed(pending, &ready);
            pending.push(Event::DispatchReady);
            promoted.push(work_item_id);
        }
    }
    Ok(promoted)
}

/// Cascade hook: when a revision prerequisite changes state, wake any
/// `active` / restarted `in_review` same-chain writers that were waiting on it.
pub(crate) fn wake_writers_after_prereq_change(
    pending: &mut PendingEvents,
    conn: &Connection,
    task_id: &str,
) -> Result<()> {
    let is_revision: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND kind = 'revision')",
        [task_id],
        |row| row.get(0),
    )?;
    if !is_revision {
        return Ok(());
    }
    let root_id = chain_root(conn, task_id)?;
    let mut members = collect_chain_revision_ids_including_deleted(conn, &root_id)?;
    members.push(root_id);
    promote_waiting_writers(pending, conn, Some(&members))?;
    Ok(())
}
