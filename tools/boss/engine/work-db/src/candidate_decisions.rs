//! Owner decisions and the shared atomic candidate-to-task path.
use super::*;
use crate::candidate_tasks::{accept_candidate_for_owner_in_transaction, candidate_origins_in_tx, get_candidate_in_tx};
use boss_engine_automation_dedup::fingerprint;
use boss_protocol::{CREATED_VIA_CANDIDATE_PREFIX, CandidateDetails, CandidateRejectReason};

fn active_product(conn: &Connection, candidate: &CandidateTask) -> Result<()> {
    anyhow::ensure!(
        query_product(conn, &candidate.product_id)?.is_some_and(|product| product.status == "active"),
        "candidate requires an active product"
    );
    Ok(())
}

pub(crate) fn open_task_duplicate(
    conn: &Connection,
    product_id: &str,
    name: &str,
    description: &str,
    excluded: &std::collections::HashSet<String>,
) -> Result<Option<String>> {
    let proposed = fingerprint(name, Some(description));
    let mut stmt = conn.prepare(
        "SELECT id, name, description FROM tasks WHERE product_id = ?1
         AND deleted_at IS NULL AND status IN ('todo', 'active', 'blocked', 'in_review')
         ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map([product_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, name, description) = row?;
        if !excluded.contains(&id) && proposed.duplicate_of(&fingerprint(&name, Some(&description))).is_some() {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn check_duplicate(conn: &Connection, candidate: &CandidateTask) -> Result<()> {
    let mut excluded = std::collections::HashSet::new();
    for origin in candidate_origins_in_tx(conn, &candidate.id)? {
        excluded.insert(origin.work_item_id);
        excluded.insert(origin.chain_root_id.clone());
        excluded.extend(crate::chain_helpers::collect_chain_revision_ids_including_deleted(
            conn,
            &origin.chain_root_id,
        )?);
    }
    if let Some(id) = open_task_duplicate(
        conn,
        &candidate.product_id,
        &candidate.name,
        &candidate.description,
        &excluded,
    )? {
        anyhow::bail!("candidate duplicates open task {id}");
    }
    Ok(())
}

/// Create and link an ordinary task inside the caller's transaction. Reusable by
/// reviewer Start after that caller has checked its additional eligibility rules.
/// Owner acceptance passes autostart=false, leaving work in Backlog.
pub fn create_task_from_candidate_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    id: &str,
    actor: &str,
    autostart: bool,
    classified_routing: bool,
) -> Result<Task> {
    let candidate = get_candidate_in_tx(tx, id)?.context("candidate not found")?;
    if let Some(task_id) = &candidate.accepted_task_id {
        return query_task(tx, task_id)?.context("accepted task no longer exists");
    }
    active_product(tx, &candidate)?;
    anyhow::ensure!(
        matches!(candidate.state.as_str(), "unreviewed" | "kept") && candidate.closure_reason.is_none(),
        "candidate is closed; restore it before accepting"
    );
    check_duplicate(tx, &candidate)?;
    let origins = candidate_origins_in_tx(tx, id)?;
    let mut project_id = candidate.project_id.clone();
    let mut postmortem_project_override = false;
    for origin in &origins {
        if let Some(task) = query_task(tx, &origin.work_item_id)?
            && task.kind == TaskKind::DesignPostmortem
        {
            project_id = task.project_id;
            postmortem_project_override = project_id.is_some();
            break;
        }
    }
    let effort = candidate
        .effort
        .as_deref()
        .map(str::parse::<boss_protocol::EffortLevel>)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let created_via = format!("{CREATED_VIA_CANDIDATE_PREFIX}{id}");
    let as_chore = !postmortem_project_override && candidate.work_kind.as_deref() == Some("chore");
    let task = if let Some(project_id) = project_id.filter(|_| !as_chore) {
        insert_task_in_tx_as_actor(
            tx,
            CreateTaskInput::builder()
                .product_id(&candidate.product_id)
                .project_id(project_id)
                .name(&candidate.name)
                .description(&candidate.description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .force_duplicate(true)
                .created_via(&created_via)
                .build(),
            actor,
        )?
    } else {
        crate::insert_helpers::insert_chore_in_tx_as_actor(
            tx,
            CreateChoreInput::builder()
                .product_id(&candidate.product_id)
                .name(&candidate.name)
                .description(&candidate.description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .force_duplicate(true)
                .created_via(&created_via)
                .build(),
            actor,
        )?
    };
    anyhow::ensure!(
        accept_candidate_for_owner_in_transaction(tx, id, &task.id, classified_routing)?,
        "candidate cannot be accepted"
    );
    crate::candidate_review::finish_candidate_review_in_transaction(
        pending,
        tx,
        id,
        "Candidate accepted",
        "candidate_accepted",
    )?;
    stage_task_board_change(pending, tx, &task.id)?;
    // Dependency insertion can change the task's status; return its committed shape.
    query_task(tx, &task.id)?.context("created task is missing")
}

fn details(conn: &Connection, candidate: CandidateTask) -> Result<CandidateDetails> {
    let age_seconds = now_string()
        .parse::<u64>()?
        .saturating_sub(candidate.created_at.parse()?);
    let origins = candidate_origins_in_tx(conn, &candidate.id)?;
    Ok(CandidateDetails {
        candidate,
        age_seconds,
        origins,
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn candidate_details(&self, candidate: CandidateTask) -> Result<CandidateDetails> {
        let conn = self.connect()?;
        details(&conn, candidate)
    }

    pub fn accept_candidate(&self, id: &str, actor: &str, classified_routing: bool) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let task = create_task_from_candidate_in_transaction(&tx, &mut pending, id, actor, false, classified_routing)?;
        self.commit_pending(tx, pending)?;
        Ok(task)
    }

    pub fn reject_candidate(&self, id: &str, reason: Option<CandidateRejectReason>) -> Result<CandidateDetails> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        anyhow::ensure!(
            crate::candidate_review::reject_candidate_in_transaction(
                &mut pending,
                &tx,
                id,
                reason.map_or("Candidate rejected", CandidateRejectReason::as_str),
                "candidate_rejected",
            )?,
            "candidate is missing or already closed"
        );
        tx.execute(
            "UPDATE candidate_tasks SET rejection_reason = ?2, owner_final = 1 WHERE id = ?1",
            params![id, reason.map(CandidateRejectReason::as_str)],
        )?;
        let result = details(&tx, get_candidate_in_tx(&tx, id)?.context("candidate not found")?)?;
        self.commit_pending(tx, pending)?;
        Ok(result)
    }

    pub fn restore_candidate(&self, id: &str) -> Result<CandidateDetails> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidate = get_candidate_in_tx(&tx, id)?.context("candidate not found")?;
        anyhow::ensure!(
            candidate.state == "rejected"
                || matches!(
                    candidate.closure_reason.as_deref(),
                    Some("origins_deleted" | "product_archived")
                ),
            "only rejected or lapsed candidates can be restored"
        );
        active_product(&tx, &candidate)?;
        check_duplicate(&tx, &candidate)?;
        let mut pending = PendingEvents::new();
        if candidate.state == "kept" {
            // A lapsed candidate that was already kept preserves its Keep verdict
            // and review audit so it remains acceptable even when its origins were deleted.
            tx.execute(
                "UPDATE candidate_tasks SET closure_reason = NULL, duplicate_task_id = NULL,
                 owner_final = 1, updated_at = ?2 WHERE id = ?1",
                params![id, now_string()],
            )?;
        } else {
            crate::candidate_review::finish_candidate_review_in_transaction(
                &mut pending,
                &tx,
                id,
                "Candidate restored",
                "candidate_restored",
            )?;
            tx.execute(
                "UPDATE candidate_tasks SET state = 'unreviewed', rejection_reason = NULL, rejected_at = NULL,
                 closure_reason = NULL, duplicate_task_id = NULL, owner_final = 1, updated_at = ?2 WHERE id = ?1",
                params![id, now_string()],
            )?;
            tx.execute("DELETE FROM candidate_reviews WHERE candidate_id = ?1", [id])?;
        }
        crate::deferred_scope_tracking::refresh_candidate_notices(&tx, id)?;
        let result = details(&tx, get_candidate_in_tx(&tx, id)?.context("candidate not found")?)?;
        for origin in &result.origins {
            crate::stage_task_board_change(&mut pending, &tx, &origin.work_item_id)?;
        }
        self.commit_pending(tx, pending)?;
        Ok(result)
    }
}
