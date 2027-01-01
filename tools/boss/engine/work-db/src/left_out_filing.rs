//! Transactional filing of the reviewed parts of left-out work.
use super::*;
use crate::candidate_decisions::{
    create_task_from_candidate_in_transaction, open_task_duplicate, placement_for_candidate_in_tx,
};
use crate::candidate_tasks::{CandidateTask, candidate_origins_in_tx, get_candidate_in_tx};
use crate::left_out_work::candidate_parts;
use boss_protocol::{CREATED_VIA_CANDIDATE_PREFIX, CreationTrigger, FollowupPart};
use std::collections::HashSet;

const APPROVAL_PREFIX: &str = "file-after-split:";

pub(crate) fn approval_key(candidate_id: &str) -> String {
    format!("{APPROVAL_PREFIX}{candidate_id}")
}

pub(crate) fn has_approval(conn: &Connection, candidate_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
        [approval_key(candidate_id)],
        |row| row.get(0),
    )?)
}

pub(crate) fn cancel_approval(conn: &Connection, candidate_id: &str) -> Result<()> {
    conn.execute("DELETE FROM metadata WHERE key = ?1", [approval_key(candidate_id)])?;
    Ok(())
}

pub(crate) fn part_duplicate(
    conn: &Connection,
    candidate: &CandidateTask,
    part: &FollowupPart,
) -> Result<Option<String>> {
    let mut excluded = HashSet::new();
    for origin in candidate_origins_in_tx(conn, &candidate.id)? {
        excluded.extend(crate::chain_helpers::collect_chain_revision_ids_including_deleted(
            conn,
            &origin.chain_root_id,
        )?);
        excluded.insert(origin.work_item_id);
        excluded.insert(origin.chain_root_id);
    }
    open_task_duplicate(
        conn,
        &candidate.product_id,
        &part.title,
        &part_description(&part.brief, &candidate.description),
        &excluded,
    )
}

pub(crate) fn awaiting_split(conn: &Connection, candidate_id: &str) -> Result<bool> {
    if crate::bg_coordinator::unavailable(conn)? {
        return Ok(false);
    }
    Ok(conn.query_row(
        // Recording an owner answer can supersede the event's origin snapshot.
        // The normal review sweep retries it; that does not revoke the approval.
        "SELECT EXISTS(SELECT 1 FROM candidate_reviews
         WHERE candidate_id = ?1 AND verdict IS NULL AND stalled_at IS NULL)",
        [candidate_id],
        |row| row.get(0),
    )?)
}

pub(crate) fn file_candidate_in_tx(
    pending: &mut PendingEvents,
    tx: &Connection,
    candidate_id: &str,
    actor: &str,
) -> Result<()> {
    let candidate = get_candidate_in_tx(tx, candidate_id)?.context("candidate not found")?;
    if candidate.accepted_task_id.is_some() {
        return Ok(());
    }
    let parts = candidate_parts(tx, &candidate)?;
    let original_placement = placement_for_candidate_in_tx(tx, &candidate, Default::default())?;
    let mut predecessors = Vec::new();
    let mut filed: Option<Task> = None;
    let effort = candidate
        .effort
        .as_deref()
        .map(str::parse::<boss_protocol::EffortLevel>)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    for part in &parts {
        if let Some(duplicate) = part_duplicate(tx, &candidate, part)? {
            predecessors.push(duplicate);
            continue;
        }
        let description = part_description(&part.brief, &candidate.description);
        let task = if filed.is_none() {
            tx.execute(
                "UPDATE candidate_tasks SET name = ?2, description = ?3, work_kind = ?4, updated_at = ?5 WHERE id = ?1",
                params![
                    candidate_id,
                    part.title,
                    description,
                    if part.fits_one_pr {
                        candidate.work_kind.as_deref()
                    } else {
                        Some("project")
                    },
                    now_string()
                ],
            )?;
            create_task_from_candidate_in_transaction(tx, pending, candidate_id, actor, true, true, Default::default())?
        } else {
            let input = CreateChoreInput::builder()
                .product_id(&candidate.product_id)
                .name(&part.title)
                .description(&description)
                .maybe_effort_level(effort)
                .autostart(true)
                .force_duplicate(true)
                .created_via(format!("{CREATED_VIA_CANDIDATE_PREFIX}{candidate_id}"))
                .build();
            let trigger = CreationTrigger::CoordinatorCandidate {
                candidate_id: candidate_id.to_owned(),
            };
            let project_id = match &original_placement.placement {
                crate::followup_placement::FollowupPlacement::ProjectTask { project_id } => Some(project_id.as_str()),
                crate::followup_placement::FollowupPlacement::Chore => None,
                crate::followup_placement::FollowupPlacement::NewProject => {
                    filed.as_ref().and_then(|task| task.project_id.as_deref())
                }
            };
            if !part.fits_one_pr {
                crate::followup_shape::create_project_seed(tx, input, actor, None, trigger)?
            } else if let Some(project_id) = project_id {
                insert_task_in_tx_as_actor(
                    tx,
                    CreateTaskInput::builder()
                        .product_id(&candidate.product_id)
                        .project_id(project_id)
                        .name(&part.title)
                        .description(description)
                        .maybe_effort_level(effort)
                        .autostart(true)
                        .force_duplicate(true)
                        .created_via(format!("{CREATED_VIA_CANDIDATE_PREFIX}{candidate_id}"))
                        .build(),
                    actor,
                    trigger,
                )?
            } else {
                insert_chore_in_tx_as_actor(tx, input, actor, trigger)?
            }
        };
        for predecessor in &predecessors {
            crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
                pending,
                tx,
                &task.id,
                predecessor,
                RELATION_BLOCKS,
                &now_string(),
                actor,
            )?;
        }
        stage_task_board_change(pending, tx, &task.id)?;
        predecessors = vec![task.id.clone()];
        if filed.is_none() {
            filed = Some(task);
        }
    }
    if filed.is_none()
        && let Some(duplicate) = predecessors.first()
    {
        close_as_duplicate_in_tx(pending, tx, candidate_id, duplicate)?;
    }
    Ok(())
}

/// Recover approvals persisted by older versions. New answers file immediately.
/// One unavailable product or failed filing must not roll back unrelated work.
pub(crate) fn file_ready_in_tx(conn: &Connection, pending: &mut PendingEvents) -> Result<()> {
    if !crate::left_out_work::enabled(conn)? {
        return Ok(());
    }
    let approvals = conn
        .prepare("SELECT key, value FROM metadata WHERE key >= 'file-after-split:' AND key < 'file-after-split;'")?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (key, actor) in approvals {
        let id = key.trim_start_matches(APPROVAL_PREFIX);
        conn.execute_batch("SAVEPOINT legacy_filing_approval")?;
        let mut approval_events = PendingEvents::new();
        match apply_legacy_approval(conn, &mut approval_events, id, &actor) {
            Ok(()) => {
                conn.execute_batch("RELEASE legacy_filing_approval")?;
                pending.append(approval_events);
            }
            Err(error) => {
                conn.execute_batch("ROLLBACK TO legacy_filing_approval; RELEASE legacy_filing_approval")?;
                tracing::warn!(
                    candidate_id = id,
                    ?error,
                    "could not apply stored filing approval; keeping it for retry"
                );
            }
        }
    }
    Ok(())
}

fn apply_legacy_approval(conn: &Connection, pending: &mut PendingEvents, id: &str, actor: &str) -> Result<()> {
    let Some(candidate) = get_candidate_in_tx(conn, id)? else {
        cancel_approval(conn, id)?;
        return Ok(());
    };
    if !matches!(candidate.state.as_str(), "unreviewed" | "kept")
        || candidate.closure_reason.is_some()
        || candidate.accepted_task_id.is_some()
    {
        cancel_approval(conn, id)?;
        return Ok(());
    }
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM products WHERE id = ?1 AND status = 'active')",
        [&candidate.product_id],
        |row| row.get(0),
    )?;
    if !active {
        return Ok(());
    }
    let ready = candidate.state == "kept" || (candidate.state == "unreviewed" && !awaiting_split(conn, id)?);
    if !ready {
        return Ok(());
    }
    if !matches!(
        crate::left_out_work::stored_outcome(conn, id)?,
        Some(boss_protocol::ProposedOutcome::File { .. })
    ) {
        cancel_approval(conn, id)?;
        return Ok(());
    }
    file_candidate_in_tx(pending, conn, id, actor)?;
    cancel_approval(conn, id)?;
    Ok(())
}

pub(crate) fn file_ready(db: &WorkDb) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut pending = PendingEvents::new();
    file_ready_in_tx(&tx, &mut pending)?;
    commit_and_publish(tx, pending, db.event_bus())?;
    Ok(())
}

pub(crate) fn part_description(brief: &str, source: &str) -> String {
    let (brief, source) = (brief.trim(), source.trim());
    if source.is_empty() || brief.contains(source) {
        brief.to_owned()
    } else {
        format!("{brief}\n\n## Source\n\n{source}")
    }
}

/// Close a saved suggestion that existing work already covers.
pub(crate) fn close_as_duplicate_in_tx(
    pending: &mut PendingEvents,
    tx: &Connection,
    candidate_id: &str,
    task_id: &str,
) -> Result<()> {
    let updated = tx.execute(
        "UPDATE candidate_tasks
         SET closure_reason = 'duplicate_task', duplicate_task_id = ?2, owner_final = 1, updated_at = ?3
         WHERE id = ?1 AND state IN ('unreviewed', 'kept') AND closure_reason IS NULL",
        params![candidate_id, task_id, now_string()],
    )?;
    if updated > 0 {
        crate::candidate_review::finish_candidate_review_in_transaction(
            pending,
            tx,
            candidate_id,
            "Covered by an existing task",
            "candidate_closed",
        )?;
        crate::deferred_scope_tracking::refresh_candidate_notices(tx, candidate_id)?;
    }
    Ok(())
}
