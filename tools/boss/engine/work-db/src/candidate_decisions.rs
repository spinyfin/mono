//! Owner decisions and the shared atomic candidate-to-task path.
use super::*;
use crate::candidate_tasks::{accept_candidate_for_owner_in_transaction, candidate_origins_in_tx, get_candidate_in_tx};
use crate::task_status_audit::WriteAttribution;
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

/// Reopen a rejected or lapsed candidate on the owner's say-so. The caller
/// checks that the candidate is closed.
pub(crate) fn reopen_candidate_in_transaction(pending: &mut PendingEvents, tx: &Connection, id: &str) -> Result<()> {
    let candidate = get_candidate_in_tx(tx, id)?.context("candidate not found")?;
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
            pending,
            tx,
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
    Ok(())
}

/// Where the accepter wants a candidate placed. The default follows the
/// origin's project; the two fields are mutually exclusive.
#[derive(Debug, Clone, Copy, Default)]
pub struct CandidatePlacementChoice<'a> {
    /// Leave any project and create a standalone chore.
    pub no_project: bool,
    /// Place the task in this project of the candidate's product.
    pub project_id: Option<&'a str>,
}

/// Shared placement for every part, before an oversized part creates its own project.
pub(crate) fn placement_for_candidate_in_tx(
    tx: &Connection,
    candidate: &CandidateTask,
    choice: CandidatePlacementChoice<'_>,
) -> Result<crate::followup_placement::ResolvedFollowupPlacement> {
    let origins = candidate_origins_in_tx(tx, &candidate.id)?;
    let mut postmortem_project_id: Option<Option<String>> = None;
    let mut first_origin_project_id: Option<String> = None;
    for origin in &origins {
        if let Some(task) = query_task(tx, &origin.work_item_id)? {
            let resolved = crate::followup_placement::resolve_origin_project_in_tx(tx, &task)?;
            if task.kind == TaskKind::DesignPostmortem {
                postmortem_project_id = Some(resolved);
                break;
            }
            if first_origin_project_id.is_none() {
                first_origin_project_id = resolved;
            }
        }
    }
    // With the kill switch off, only the candidate's own project is inherited.
    if !crate::followup_placement::keep_origin_project_enabled(tx)? {
        first_origin_project_id = None;
    }
    let postmortem_own_project_id = postmortem_project_id.clone().flatten();
    let origin_project_id =
        postmortem_project_id.unwrap_or_else(|| candidate.project_id.clone().or(first_origin_project_id));
    crate::followup_placement::resolve_candidate_placement_in_tx(
        tx,
        crate::followup_placement::FollowupPlacementRequest::builder()
            .origin_product_id(&candidate.product_id)
            .maybe_origin_project_id(origin_project_id.as_deref())
            .target_product_id(&candidate.product_id)
            .maybe_proposed_work_kind(candidate.work_kind.as_deref())
            .no_project(choice.no_project)
            .maybe_explicit_project_id(choice.project_id)
            .build(),
        postmortem_own_project_id.as_deref(),
    )
}

/// Create and link an ordinary task inside the caller's transaction. Reusable by
/// reviewer Start after that caller has checked its additional eligibility rules.
/// Owner acceptance passes autostart=false, leaving work in Backlog.
pub fn create_task_from_candidate_in_transaction(
    tx: &Connection,
    pending: &mut PendingEvents,
    id: &str,
    actor: &str,
    autostart: bool,
    classified_routing: bool,
    choice: CandidatePlacementChoice<'_>,
) -> Result<Task> {
    let candidate = get_candidate_in_tx(tx, id)?.context("candidate not found")?;
    if let Some(task_id) = &candidate.accepted_task_id {
        let task = query_task(tx, task_id)?.context("accepted task no longer exists")?;
        // A repeated accept returns the same task, but never silently drops a
        // placement choice the existing task does not satisfy.
        anyhow::ensure!(
            (!choice.no_project || task.project_id.is_none())
                && choice
                    .project_id
                    .is_none_or(|id| task.project_id.as_deref() == Some(id.trim())),
            "candidate was already accepted as task {task_id}; accepting again cannot change its project"
        );
        return Ok(task);
    }
    active_product(tx, &candidate)?;
    anyhow::ensure!(
        matches!(candidate.state.as_str(), "unreviewed" | "kept") && candidate.closure_reason.is_none(),
        "candidate is closed; restore it before accepting"
    );
    check_duplicate(tx, &candidate)?;
    let effort = candidate
        .effort
        .as_deref()
        .map(str::parse::<boss_protocol::EffortLevel>)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let created_via = format!("{CREATED_VIA_CANDIDATE_PREFIX}{id}");
    let trigger = boss_protocol::CreationTrigger::CoordinatorCandidate {
        candidate_id: id.to_owned(),
    };
    let resolved_placement = placement_for_candidate_in_tx(tx, &candidate, choice)?;
    // An explicit project is recorded just as `no_project` is by the placement rule.
    let placement_note = match (&resolved_placement.placement, choice.project_id) {
        (crate::followup_placement::FollowupPlacement::ProjectTask { project_id }, Some(_)) => {
            let project = query_project(tx, project_id)?.context("target project is missing")?;
            Some(format!(
                "placed in project {} ({}) by explicit choice",
                project.name, project.id
            ))
        }
        _ => resolved_placement.reason_note.clone(),
    };
    // Candidates have no decision_reason column; persist the placement reason
    // (an explicit choice, or an archived origin project) on the description.
    let description = match &placement_note {
        Some(note) if candidate.description.trim().is_empty() => format!("_Placement: {note}._"),
        Some(note) => format!("{}\n\n_Placement: {note}._", candidate.description.trim_end()),
        None => candidate.description.clone(),
    };
    let task = match resolved_placement.placement {
        crate::followup_placement::FollowupPlacement::NewProject => crate::followup_shape::create_project_seed(
            tx,
            CreateChoreInput::builder()
                .product_id(&candidate.product_id)
                .name(&candidate.name)
                .description(&description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .force_duplicate(true)
                .created_via(&created_via)
                .build(),
            actor,
            None,
            trigger,
        )?,
        crate::followup_placement::FollowupPlacement::ProjectTask { project_id } => insert_task_in_tx_with_attribution(
            tx,
            CreateTaskInput::builder()
                .product_id(&candidate.product_id)
                .project_id(project_id)
                .name(&candidate.name)
                .description(&description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .force_duplicate(true)
                .created_via(&created_via)
                .build(),
            WriteAttribution {
                actor,
                provenance: None,
            },
            trigger,
        )?,
        crate::followup_placement::FollowupPlacement::Chore => {
            crate::insert_helpers::insert_chore_in_tx_with_attribution(
                tx,
                CreateChoreInput::builder()
                    .product_id(&candidate.product_id)
                    .name(&candidate.name)
                    .description(&description)
                    .maybe_effort_level(effort)
                    .autostart(autostart)
                    .force_duplicate(true)
                    .created_via(&created_via)
                    .build(),
                WriteAttribution {
                    actor,
                    provenance: None,
                },
                trigger,
            )?
        }
    };
    anyhow::ensure!(
        accept_candidate_for_owner_in_transaction(tx, id, &task.id, classified_routing)?,
        "candidate cannot be accepted"
    );
    let finish_message = match &placement_note {
        Some(note) => format!("Candidate accepted ({note})"),
        None => "Candidate accepted".to_owned(),
    };
    crate::candidate_review::finish_candidate_review_in_transaction(
        pending,
        tx,
        id,
        &finish_message,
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
        self.accept_candidate_with_placement(id, actor, classified_routing, CandidatePlacementChoice::default())
    }

    pub fn accept_candidate_with_placement(
        &self,
        id: &str,
        actor: &str,
        classified_routing: bool,
        choice: CandidatePlacementChoice<'_>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let task =
            create_task_from_candidate_in_transaction(&tx, &mut pending, id, actor, false, classified_routing, choice)?;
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
        reopen_candidate_in_transaction(&mut pending, &tx, id)?;
        crate::deferred_scope_tracking::refresh_candidate_notices(&tx, id)?;
        let result = details(&tx, get_candidate_in_tx(&tx, id)?.context("candidate not found")?)?;
        for origin in &result.origins {
            crate::stage_task_board_change(&mut pending, &tx, &origin.work_item_id)?;
        }
        self.commit_pending(tx, pending)?;
        Ok(result)
    }
}
