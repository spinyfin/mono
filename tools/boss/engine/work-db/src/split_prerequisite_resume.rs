//! Event-driven continuation of a recorded over-limit split.
//!
//! Ordinary dependency unblocking only visits `blocked` rows and does not
//! restart an implementation that already delivered a PR. A split is an
//! explicit promise of more work, even if its owner is already in review.

use super::*;
use crate::task_status_audit::WriteAttribution;
use boss_protocol::{CreationTrigger, LAST_STATUS_ACTOR_ENGINE, TriggerSplitStep};

const SPLIT_HEADING: &str = "## Over-limit change split automatically (";
const RESUMED_HEADING: &str = "## Split prerequisite continuation";
const ORIGINAL_SCOPE_HEADING: &str = "## Original scope";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG],
        |row| row.get(0),
    )?)
}

/// True when this row is an engine-auto split continuation that has not yet
/// recorded a resume note.
pub(crate) fn is_waiting_split_continuation(task: &Task) -> bool {
    task.created_via == CREATED_VIA_ENGINE_AUTO
        && task.description.contains(SPLIT_HEADING)
        && !task.description.contains(RESUMED_HEADING)
}

/// Unsatisfied `blocks` edges on an engine-auto split continuation. Empty when
/// this row is not a pre-resume waiting revision, or when every stored edge is
/// already satisfied (done, archived, or otherwise non-gating).
pub(crate) fn split_wait_prerequisites(conn: &Connection, task: &Task) -> Result<Vec<String>> {
    if !is_waiting_split_continuation(task) {
        return Ok(Vec::new());
    }
    let gating = deps::gating_prereqs_for(conn, &task.id)?;
    Ok(deps::prerequisites_of(conn, &task.id, Some(RELATION_BLOCKS))?
        .into_iter()
        .map(|edge| edge.prerequisite_id)
        .filter(|id| gating.iter().any(|gating_id| gating_id == id))
        .collect())
}

/// Remaining split scope for a chore that replaces a waiting revision after
/// its parent PR ends.
pub(crate) fn successor_description(rev: &Task, root: &Task) -> String {
    let lifecycle = match root.pr_url.as_deref().filter(|url| !url.is_empty()) {
        Some(url) => format!("The original PR {url} merged or closed. Continue on a new PR from main.\n\n"),
        None => String::new(),
    };
    format!(
        "{lifecycle}Rebase onto the repository default branch (main) with the completed prerequisite's changes. \
         Finish the remaining scope and measurements recorded below; do not redo the prerequisite's work.\n\n{}\n\n\
         {ORIGINAL_SCOPE_HEADING}\n\n{}",
        rev.description, root.description
    )
}

/// Move a split wait, and any durable resume request, from a tombstoned
/// revision onto the chore that replaced it.
///
/// Gating (unsatisfied) edges go through new-edge validation. Already-satisfied
/// edges are copied without that validation so an archived or soft-deleted
/// prerequisite cannot roll back the surrounding transaction, while
/// [`resume`]'s declared-edge check still matches.
///
/// `resume_inline` is set when the caller will invoke [`resume`] on `to_id` in
/// this transaction: the wakeup event is then skipped. Otherwise a wakeup is
/// emitted only when no gating prerequisites remain on the replacement.
pub(crate) fn transfer_split_wait(
    pending: &mut PendingEvents,
    conn: &Connection,
    from_id: &str,
    to_id: &str,
    now: &str,
    resume_inline: bool,
) -> Result<()> {
    if from_id == to_id {
        return Ok(());
    }
    let gating = deps::gating_prereqs_for(conn, from_id)?;
    for edge in deps::prerequisites_of(conn, from_id, Some(RELATION_BLOCKS))? {
        if gating.iter().any(|id| id == &edge.prerequisite_id) {
            add_dependency_edge_in_tx(pending, conn, to_id, &edge.prerequisite_id, RELATION_BLOCKS, now)?;
        } else {
            deps::insert_edge(conn, to_id, &edge.prerequisite_id, RELATION_BLOCKS, now)?;
        }
        deps::delete_edge(conn, from_id, &edge.prerequisite_id, RELATION_BLOCKS)?;
    }
    let old_key = crate::split_prerequisite_requests::request_key(from_id);
    let new_key = crate::split_prerequisite_requests::request_key(to_id);
    let had_request = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [old_key.as_str()], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .is_some();
    if had_request {
        conn.execute("DELETE FROM metadata WHERE key = ?1", [old_key])?;
    }
    let gated = !deps::gating_prereqs_for(conn, to_id)?.is_empty();
    // Keep a request only when a wakeup should fire. A leftover request on a
    // still-gated successor skips ordinary dependency repair and leaves
    // WaitingDependency stranded. Inline resume() sees transferred edges as
    // the declared wait and returns early while other prerequisites remain.
    if had_request && !gated {
        let value = query_task(conn, to_id)?
            .map(|task| task.description)
            .unwrap_or_default();
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![new_key, value],
        )?;
    }
    if had_request && !resume_inline && !gated {
        pending.push(boss_event_bus::Event::DependencyPrereqsSatisfied {
            task_id: to_id.to_owned(),
        });
    }
    Ok(())
}

fn resume_parent_close_successor(
    pending: &mut PendingEvents,
    conn: &Connection,
    task: &Task,
    now: &str,
    pr_state: Option<PrOpenState>,
) -> Result<()> {
    let Some(successor_id) = task
        .archived_reason
        .as_deref()
        .and_then(chore_id_from_parent_close_reason)
    else {
        return Ok(());
    };
    if successor_id == task.id {
        return Ok(());
    }
    let Some(successor) = query_task(conn, successor_id)? else {
        return Ok(());
    };
    if successor.deleted_at.is_some() {
        return Ok(());
    }
    if successor.status.is_terminal() {
        drop_tombstone_split_wait(conn, &task.id)?;
        return Ok(());
    }
    if !successor.description.contains(ORIGINAL_SCOPE_HEADING)
        && let Some(root) = get_chain_root_task(conn, &task.id)?
    {
        conn.execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            params![successor_id, append_original_scope(&successor.description, &root)],
        )?;
    }
    transfer_split_wait(pending, conn, &task.id, successor_id, now, true)?;
    resume(pending, conn, successor_id, now, pr_state)?;
    maybe_engine_unblock_dependent(pending, conn, successor_id, now)?;
    // Drop a transferred request unless resume() just enqueued a GitHub lookup
    // (ungated, no continuation note yet). A gated leftover skips graph repair.
    let successor = query_task(conn, successor_id)?.unwrap_or(successor);
    let gated = !deps::gating_prereqs_for(conn, successor_id)?.is_empty();
    if gated || successor.description.contains(RESUMED_HEADING) {
        conn.execute(
            "DELETE FROM metadata WHERE key = ?1",
            [crate::split_prerequisite_requests::request_key(successor_id)],
        )?;
    }
    Ok(())
}

fn append_original_scope(description: &str, root: &Task) -> String {
    if description.contains(ORIGINAL_SCOPE_HEADING) {
        description.to_owned()
    } else {
        format!("{description}\n\n{ORIGINAL_SCOPE_HEADING}\n\n{}", root.description)
    }
}

fn drop_tombstone_split_wait(conn: &Connection, from_id: &str) -> Result<()> {
    for edge in deps::prerequisites_of(conn, from_id, Some(RELATION_BLOCKS))? {
        deps::delete_edge(conn, from_id, &edge.prerequisite_id, RELATION_BLOCKS)?;
    }
    conn.execute(
        "DELETE FROM metadata WHERE key = ?1",
        [crate::split_prerequisite_requests::request_key(from_id)],
    )?;
    Ok(())
}

/// Called only by the prerequisite status-change cascade, before its ordinary
/// blocked-row handling. The description is the durable split record, including
/// splits written before this hook existed. A continuation note in the same
/// transaction makes duplicate completion events harmless.
pub(crate) fn resume(
    pending: &mut PendingEvents,
    conn: &Connection,
    dependent_id: &str,
    now: &str,
    pr_state: Option<PrOpenState>,
) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    let Some(task) = query_task(conn, dependent_id)? else {
        return Ok(());
    };
    let Some((_, split)) = task.description.rsplit_once(SPLIT_HEADING) else {
        return Ok(());
    };
    if split.contains(RESUMED_HEADING) {
        return Ok(());
    }
    // Parent-close conversion tombstones the waiting revision and used to
    // drop its wait. Follow the replacement before gating so remaining
    // prerequisites still park the successor.
    if task.deleted_at.is_some() {
        return resume_parent_close_successor(pending, conn, &task, now, pr_state);
    }
    if !deps::gating_prereqs_for(conn, dependent_id)?.is_empty() {
        return Ok(());
    }
    // A description alone is not a dependency declaration. Require the exact
    // prerequisite named in the split note to have a satisfied blocks edge.
    let declared = deps::prerequisites_of(conn, dependent_id, Some(RELATION_BLOCKS))?
        .iter()
        .any(|edge| split.contains(&format!("(`{}`)", edge.prerequisite_id)));
    let recorded = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [crate::split_prerequisite_requests::request_key(dependent_id)],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some_and(|description| description == task.description);
    if !parking::upkeep_eligible(conn, dependent_id)? {
        tracing::info!(%dependent_id, "split prerequisite completed; continuation remains parked");
        return Ok(());
    }
    if !declared && !recorded {
        return Ok(());
    }
    let root = get_chain_root_task(conn, &task.id)?.unwrap_or_else(|| task.clone());
    let mut brief = format!(
        "Rebase onto the repository default branch (main) with the completed prerequisite's changes. \
         Finish the remaining scope and measurements recorded below; do not redo the prerequisite's work.\n\n{}",
        task.description
    );
    if task.kind == TaskKind::Revision {
        brief.push_str(&format!("\n\n{ORIGINAL_SCOPE_HEADING}\n\n{}", root.description));
    }
    let continuation = if let Some(pr_url) = root.pr_url.as_deref().filter(|url| !url.is_empty()) {
        let Some(state) = pr_state else {
            crate::split_prerequisite_requests::enqueue(pending, conn, &task)?;
            return Ok(());
        };
        match state {
            PrOpenState::Open => {
                if root.status.is_terminal() {
                    crate::task_status_audit::execute(
                        conn,
                        "split_prerequisite_resume",
                        LAST_STATUS_ACTOR_ENGINE,
                        "UPDATE tasks SET status = 'in_review', completed_at = NULL, updated_at = ?2,
                         last_status_actor = 'engine' WHERE id = ?1",
                        params![root.id, now],
                    )?;
                }
                let waiting = query_latest_execution_for_work_item(conn, &task.id)?;
                let reuse = task.kind == TaskKind::Revision
                    && task.status == TaskStatus::Blocked
                    && task.blocked_reason.as_deref() == Some("dependency")
                    && waiting.as_ref().is_some_and(|execution| {
                        execution.kind == ExecutionKind::RevisionImplementation
                            && execution.status == ExecutionStatus::WaitingDependency
                    });
                if reuse {
                    // Older split producers already created a waiting revision.
                    // Resume that row, carrying its root's remaining scope too.
                    let description = brief.clone();
                    conn.execute(
                        "UPDATE tasks SET description = ?2 WHERE id = ?1",
                        params![task.id, description],
                    )?;
                    format!("The prerequisite completed. Continuing this revision on {pr_url}.")
                } else {
                    // A finished revision must not remain a stale sequencing
                    // writer in front of its replacement. Preserve live runs;
                    // the sequencing gate will wait for those normally.
                    if task.kind == TaskKind::Revision && query_live_execution_for_work_item(conn, &task.id)?.is_none()
                    {
                        archive_revision_task_as_actor(
                            conn,
                            pending,
                            &task.id,
                            now,
                            ArchiveProvenance::new(
                                "split_prerequisite_continuation",
                                "Remaining split scope moves to a fresh revision",
                            ),
                            LAST_STATUS_ACTOR_ENGINE,
                        )?;
                    }
                    let revision = crate::revision_helpers::assert_parent_revisable_and_insert_with_attribution(
                        pending,
                        conn,
                        CreateRevisionInput::builder()
                            .parent_task_id(&root.id)
                            .name(format!("Finish split work: {}", task.name))
                            .description(brief)
                            .created_via(CREATED_VIA_ENGINE_AUTO)
                            .maybe_effort_level(task.effort_level)
                            .maybe_model_override(task.model_override.clone())
                            .build(),
                        &StaticPrStateChecker(PrOpenState::Open),
                        WriteAttribution {
                            actor: LAST_STATUS_ACTOR_ENGINE,
                            provenance: None,
                        },
                        CreationTrigger::PrerequisiteSplit {
                            step: TriggerSplitStep::Continuation,
                            origin_work_item_id: task.id.clone(),
                            proposal_id: None,
                        },
                    )?;
                    stage_task_board_change(pending, conn, &revision.id)?;
                    format!(
                        "The prerequisite completed. Remaining scope and measurements continue in revision `{}` on {pr_url}.",
                        revision.id
                    )
                }
            }
            state @ (PrOpenState::Merged | PrOpenState::ClosedUnmerged) => {
                let lifecycle = if state == PrOpenState::Merged {
                    "merged"
                } else {
                    "closed without merging"
                };
                let chore = insert_chore_in_tx(
                    conn,
                    CreateChoreInput::builder()
                        .product_id(&task.product_id)
                        .name(format!("Finish split work: {}", task.name))
                        .description(format!(
                            "The original PR {pr_url} is {lifecycle}. Continue on a new PR from main.\n\n{brief}"
                        ))
                        .autostart(true)
                        .force_duplicate(true)
                        .created_via(CREATED_VIA_ENGINE_AUTO)
                        .maybe_repo_remote_url(root.repo_remote_url.clone())
                        .maybe_effort_level(task.effort_level)
                        .maybe_model_override(task.model_override.clone())
                        .priority(super::critical_priority::inherited_priority(&task.priority))
                        .build(),
                    CreationTrigger::PrerequisiteSplit {
                        step: TriggerSplitStep::Continuation,
                        origin_work_item_id: task.id.clone(),
                        proposal_id: None,
                    },
                )?;
                reconcile_work_item_execution(
                    conn,
                    &mut ExecutionReconcileResult::default(),
                    &chore.id,
                    ExecutionKind::ChoreImplementation,
                    ExecutionStatus::Ready,
                )?;
                stage_task_board_change(pending, conn, &chore.id)?;
                if task.kind == TaskKind::Revision {
                    abandon_pending_executions(
                        pending,
                        conn,
                        &task.id,
                        now,
                        crate::task_status_audit::abandon_cause::PARENT_CLOSED_REVISION,
                    )?;
                    archive_revision_task_as_actor(
                        conn,
                        pending,
                        &task.id,
                        now,
                        ArchiveProvenance::new(
                            ARCHIVE_MECHANISM_PARENT_CLOSE_DISPATCH_RECONCILIATION,
                            &format!("Original PR {lifecycle}; split work continues in chore {}", chore.id),
                        ),
                        LAST_STATUS_ACTOR_ENGINE,
                    )?;
                }
                format!(
                    "The prerequisite completed, but {pr_url} is {lifecycle}. Remaining scope and measurements continue in chore `{}` on a new PR.",
                    chore.id
                )
            }
        }
    } else {
        // Keep the existing no-PR continuation and workspace preference, even
        // when a lifecycle reconciliation moved the item out of blocked.
        if query_live_execution_for_work_item(conn, &task.id)?.is_none() {
            crate::task_status_audit::execute(
                conn,
                "split_prerequisite_resume",
                LAST_STATUS_ACTOR_ENGINE,
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency',
                 autostart = 1, completed_at = NULL, last_status_actor = 'engine', updated_at = ?2 WHERE id = ?1",
                params![task.id, now],
            )?;
            let previous = query_latest_execution_for_work_item(conn, &task.id)?;
            crate::prerequisite_question::queue_continuation_for_execution(
                conn,
                &task,
                previous.as_ref().map(|e| e.id.as_str()).unwrap_or(""),
                ExecutionStatus::Ready,
            )?;
        }
        "The prerequisite completed. Remaining scope and measurements continue in this item's implementation."
            .to_owned()
    };
    conn.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
        params![task.id, format!("\n\n{RESUMED_HEADING}\n\n{continuation}\n"), now],
    )?;
    stage_task_board_change(pending, conn, &task.id)?;
    Ok(())
}

#[cfg(test)]
mod tests;
