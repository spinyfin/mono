//! Atomic recovery of an automatic revision that never began work.
use super::*;
use crate::chain_helpers::{ArchiveProvenance, archive_revision_task_as_actor};
use boss_protocol::{CREATED_VIA_PROGRESSION_REBASE_PREFIX, LAST_STATUS_ACTOR_PROGRESSION};

pub(super) fn apply(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &boss_protocol::SupersedeRevisionProposalPayload,
    checker: &dyn PrStateChecker,
) -> VerbResult<Applied> {
    let verb = ProposalKind::SupersedeRevision;
    let refuse = |message: &str| ProgressionVerbRefusal::Precondition {
        verb: verb.to_string(),
        message: message.into(),
    };
    let target = via_engine_path(verb, resolve_target(conn, &payload.revision))?;
    ctx.scope(conn, &target)?;
    ctx.refuse_repeat(conn, verb, &target)?;
    ctx.refuse_over_budget(conn)?;
    let root = chain_root(conn, &ctx.item.id)?;
    let revision = query_task(conn, &target)?
        .filter(|t| t.kind == TaskKind::Revision && t.deleted_at.is_none() && !t.status.is_terminal())
        .ok_or_else(|| refuse("target must be an open revision"))?;
    if chain_root(conn, &target)? != root {
        return Err(ProgressionVerbRefusal::NotAChainRevision { target }.into());
    }
    let automatic = [
        CREATED_VIA_PROGRESSION_PREFIX,
        boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
        boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
        boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
        boss_protocol::CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
    ]
    .iter()
    .any(|prefix| revision.created_via.starts_with(prefix));
    if !automatic {
        return Err(refuse("revision was not created by progression or the engine").into());
    }
    let root_task = query_task(conn, &root)?.context("missing chain root")?;
    for item in [&ctx.item, &revision, &root_task] {
        effects::refuse_owner_holds(conn, item, verb)?;
        if item.deferred
            || item.human_driven
            || (item.status == TaskStatus::Blocked && item.last_status_actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN)
            || crate::parking::is_parked(conn, &item.id)?
            || matches!(
                item.blocked_reason.as_deref(),
                Some("awaiting_operator_answer" | "question_dismissed")
            )
        {
            return Err(refuse("an owner hold must be resolved before replacing this revision").into());
        }
    }
    if !root_task
        .pr_mergeable_state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("conflicting"))
    {
        return Err(refuse("the PR must have an observed merge conflict to need a rebase").into());
    }
    // No run, lease, workspace, or prior implementation may be discarded. An
    // explicit start stamps even a reused pending row; legacy NULL provenance
    // cannot prove that the owner did not start it and therefore fails closed.
    let unsafe_history: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions e WHERE e.work_item_id = ?1
         AND e.kind <> 'progression' AND (
             e.status NOT IN ('queued','ready','waiting_dependency','cancelled','abandoned')
             OR e.started_at IS NOT NULL OR e.cube_lease_id IS NOT NULL
             OR e.workspace_path IS NOT NULL OR e.cube_workspace_id IS NOT NULL
             OR e.pr_head_after IS NOT NULL
             OR EXISTS(SELECT 1 FROM work_runs r WHERE r.execution_id = e.id)
             OR NOT (COALESCE(e.created_via, '') = 'engine:revision-reconcile'
                     OR COALESCE(e.created_via, '') GLOB 'progression:*')))",
        [&target],
        |row| row.get(0),
    )?;
    if unsafe_history {
        return Err(refuse("revision has started, claimed, owner-started, or unattributed execution history").into());
    }
    // Conflict ordering also demotes queued sibling writers. Do not use that
    // path if it would move an owner's pending execution (or a legacy row
    // whose origin is unknown). Live siblings are only waited on.
    let protected_sibling: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions e
         JOIN progression_chain_roots c ON c.task_id = e.work_item_id
         JOIN tasks t ON t.id = e.work_item_id
         WHERE c.root_id = ?1 AND e.work_item_id <> ?2
           AND e.kind = 'revision_implementation'
           AND e.status IN ('queued','ready','waiting_dependency')
           AND NOT ((COALESCE(e.created_via, '') = 'engine:revision-reconcile'
                    OR COALESCE(e.created_via, '') GLOB 'progression:*')
               AND (t.created_via GLOB 'progression:*' OR t.created_via GLOB 'merge-conflict:*'
                    OR t.created_via GLOB 'ci-fix:*' OR t.created_via GLOB 'pr_review:*'
                    OR t.created_via GLOB 'attention_conflict_recovery:*')))",
        params![root, target],
        |row| row.get(0),
    )?;
    if protected_sibling {
        return Err(refuse("rebase ordering would move owner-started or unattributed pending work").into());
    }
    // Transferring an edge through the dependency helper can block and cancel
    // its dependent. Refuse before mutation if that would interrupt a worker.
    let live_dependent: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_item_dependencies d
         JOIN work_executions e ON e.work_item_id = d.dependent_id
         WHERE d.prerequisite_id = ?1 AND e.kind <> 'progression'
           AND e.status IN ('claimed', 'running', 'waiting_human'))",
        [&target],
        |row| row.get(0),
    )?;
    if live_dependent {
        return Err(refuse("replacement would gate a live or claimed dependent").into());
    }
    // Retain unmet external prerequisites. Satisfied edges need no new gate;
    // archived prerequisites cannot be redeclared. Same-chain edges are writer
    // ordering: the conflict helper moves queued work behind the rebase.
    let edges = deps::list_edges_touching(conn, &target)?;
    let gating = deps::gating_prereqs_for(conn, &target)?;
    let mut prerequisites = Vec::new();
    for edge in &edges {
        if edge.dependent_id == target
            && edge.relation == RELATION_BLOCKS
            && gating.contains(&edge.prerequisite_id)
            && chain_root(conn, &edge.prerequisite_id)? != root
        {
            prerequisites.push(edge.prerequisite_id.clone());
        }
    }
    let now = now_string();
    let actor = LAST_STATUS_ACTOR_PROGRESSION;
    let reason = format!("Superseded by progression run {}: {}", ctx.execution_id, payload.reason);
    let operation = crate::task_status_audit::begin_operation_on(conn)?;
    crate::chain_helpers::abandon_pending_item_work_executions(
        pending,
        conn,
        &target,
        &now,
        crate::task_status_audit::AbandonCause {
            code: "progression_superseded_revision",
            path: "supersede_revision",
            detail: &reason,
            actor,
        },
    )?;
    archive_revision_task_as_actor(
        conn,
        &target,
        &now,
        ArchiveProvenance::new("progression_superseded_revision", &reason),
        actor,
    )?;
    let replacement = via_engine_path(verb, assert_parent_revisable_and_insert_as_actor(
        pending, conn, CreateRevisionInput::builder()
            .parent_task_id(root)
            .name("Rebase and resume automatic revision")
            .description(format!("Rebase the existing PR onto its current default branch, preserving both sides of conflicts, then complete the original revision below.\n\nRecovery reason: {}\n\n{}", payload.reason, revision.description))
            .created_via(format!("{CREATED_VIA_PROGRESSION_REBASE_PREFIX}{}", ctx.execution_id))
            .depends_on(prerequisites)
            .reasoning(ReasoningMode::Standard)
            .force_duplicate(true)
            .build(), checker, actor,
    ))?;
    conn.execute(
        "UPDATE tasks SET last_status_actor = ?2 WHERE id = ?1",
        params![replacement.id, actor],
    )?;
    // Superseding is not completion: external dependents still need the work
    // carried by the replacement. Install their new edge before the archive
    // cascade can release them. Same-chain dependents also retain that order.
    for edge in edges {
        if edge.prerequisite_id == target {
            via_engine_path(
                verb,
                crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
                    pending,
                    conn,
                    &edge.dependent_id,
                    &replacement.id,
                    &edge.relation,
                    &now,
                    actor,
                ),
            )?;
        }
    }
    cascade_dependents_after_prereq_status_change(pending, conn, &target, "archived", &now)?;
    stage_task_board_change(pending, conn, &target)?;
    stage_task_board_change(pending, conn, &replacement.id)?;
    operation.end()?;
    Ok(Applied {
        subject: target,
        result_ref: Some(replacement.id),
        signal_retirement: None,
    })
}
