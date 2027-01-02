//! Atomic recovery of an automatic revision that never began work.
use super::*;
use crate::chain_helpers::{ArchiveProvenance, archive_revision_task_as_actor};
use crate::task_status_audit::WriteAttribution;
use boss_protocol::{
    AUTOMATIC_REVISION_PREFIXES, CREATED_VIA_ENGINE_REVISION_RECONCILE, CREATED_VIA_PROGRESSION_PREFIX,
    CREATED_VIA_PROGRESSION_REBASE_PREFIX, LAST_STATUS_ACTOR_PROGRESSION,
};

fn automatic_created_via_sql(expr: &str) -> String {
    AUTOMATIC_REVISION_PREFIXES
        .iter()
        .map(|prefix| format!("{expr} GLOB '{prefix}*'"))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn automatic_execution_created_via_sql(expr: &str) -> String {
    format!(
        "(COALESCE({expr}, '') = '{CREATED_VIA_ENGINE_REVISION_RECONCILE}' OR COALESCE({expr}, '') GLOB '{CREATED_VIA_PROGRESSION_PREFIX}*')"
    )
}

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
    let root = chain_root(conn, &ctx.item.id)?;
    if let Some(open) = effects::open_progression_revision(conn, &root)?
        && open != target
    {
        return Err(ProgressionVerbRefusal::OpenProgressionRevision { revision: open }.into());
    }
    let accounting_item = if target == ctx.item.id {
        root.clone()
    } else {
        ctx.item.id.clone()
    };
    ctx.refuse_repeat_on(conn, verb, &target, &accounting_item)?;
    refuse_over_create_budget(conn, &accounting_item)?;
    let revision = query_task(conn, &target)?
        .filter(|t| t.kind == TaskKind::Revision && t.deleted_at.is_none() && !t.status.is_terminal())
        .ok_or_else(|| refuse("target must be an open revision"))?;
    if chain_root(conn, &target)? != root {
        return Err(ProgressionVerbRefusal::NotAChainRevision { target }.into());
    }
    if revision.created_via.starts_with(CREATED_VIA_PROGRESSION_REBASE_PREFIX) {
        return Err(refuse("a progression rebase replacement cannot be superseded again").into());
    }
    if !AUTOMATIC_REVISION_PREFIXES
        .iter()
        .any(|prefix| revision.created_via.starts_with(prefix))
    {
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
    // owner or board start records `owner_started_at` even when a reused
    // pending row keeps its `progression:<exec>` stamp for churn counting.
    // Legacy NULL provenance cannot prove that the owner did not start it
    // and therefore fails closed.
    let execution_ok = automatic_execution_created_via_sql("e.created_via");
    let unsafe_history: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM work_executions e WHERE e.work_item_id = ?1
         AND e.kind <> 'progression' AND (
             e.status NOT IN ('queued','ready','waiting_dependency','cancelled','abandoned')
             OR e.started_at IS NOT NULL OR e.cube_lease_id IS NOT NULL
             OR e.workspace_path IS NOT NULL OR e.cube_workspace_id IS NOT NULL
             OR e.pr_head_after IS NOT NULL
             OR e.owner_started_at IS NOT NULL
             OR EXISTS(SELECT 1 FROM work_runs r WHERE r.execution_id = e.id)
             OR NOT {execution_ok}))"
        ),
        [&target],
        |row| row.get(0),
    )?;
    if unsafe_history {
        return Err(refuse("revision has started, claimed, owner-started, or unattributed execution history").into());
    }
    // Conflict ordering also demotes queued sibling writers. Do not use that
    // path if it would move an owner's pending execution (or a legacy row
    // whose origin is unknown). Live siblings are only waited on.
    let task_ok = automatic_created_via_sql("t.created_via");
    let protected_sibling: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM work_executions e
         JOIN progression_chain_roots c ON c.task_id = e.work_item_id
         JOIN tasks t ON t.id = e.work_item_id
         WHERE c.root_id = ?1 AND e.work_item_id <> ?2
           AND e.kind = 'revision_implementation'
           AND e.status IN ('queued','ready','waiting_dependency')
           AND (e.owner_started_at IS NOT NULL OR NOT ({execution_ok} AND ({task_ok}))))"
        ),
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
        pending,
        &target,
        &now,
        ArchiveProvenance::new("progression_superseded_revision", &reason),
        actor,
    )?;
    let replacement = via_engine_path(verb, assert_parent_revisable_and_insert_with_attribution(
        pending, conn, CreateRevisionInput::builder()
            .parent_task_id(root)
            .name("Rebase and resume automatic revision")
            .description(format!("Rebase the existing PR onto its current default branch, preserving both sides of conflicts, then complete the original revision below.\n\nRecovery reason: {}\n\n{}", payload.reason, revision.description))
            .created_via(format!("{CREATED_VIA_PROGRESSION_REBASE_PREFIX}{}", ctx.execution_id))
            .depends_on(prerequisites)
            .maybe_effort_level(revision.effort_level)
            .maybe_effort_matched_rule(revision.effort_matched_rule.clone())
            .maybe_effort_reasons(revision.effort_reasons.clone())
            .maybe_model_override(revision.model_override.clone())
            .maybe_driver(revision.driver.clone())
            .reasoning(revision.reasoning.unwrap_or(ReasoningMode::Standard))
            .force_duplicate(true)
            .build(), checker,
        WriteAttribution { actor, provenance: None },
        effects::progression_trigger("rebase", &target),
    ))?;
    effects::stamp_progression_actor(conn, &replacement.id)?;
    // Review-state and trigger-ledger readers discover the live fix
    // vehicle through `revision_task_id`. Move those pointers with this
    // supersession so conflict_watch / ci_watch / review-state follow the
    // replacement instead of treating the archived target as dead and
    // minting a competing `merge-conflict:` or `ci-fix:` repair beside it.
    // `progression_actions.subject`/`result_ref` is the provenance for the
    // move. Terminal ledger rows stay on the archived target.
    conn.execute(
        "UPDATE pr_review_verdicts SET revision_task_id = ?2 WHERE revision_task_id = ?1",
        params![target, replacement.id],
    )?;
    conn.execute(
        "UPDATE conflict_resolutions
            SET revision_task_id = ?2
          WHERE revision_task_id = ?1
            AND status IN ('pending', 'running')",
        params![target, replacement.id],
    )?;
    conn.execute(
        "UPDATE ci_remediations
            SET revision_task_id = ?2
          WHERE revision_task_id = ?1
            AND status IN ('pending', 'running')",
        params![target, replacement.id],
    )?;
    // Superseding is not completion: external dependents still need the work
    // carried by the replacement. Install their new edge before the archive
    // cascade can release them. Same-chain dependents also retain that order.
    // Terminal and tombstoned dependents keep their historical edge on the
    // archived target; re-adding them would fail closed as unknown.
    for edge in edges {
        if edge.prerequisite_id == target {
            let Some(dependent) = query_task(conn, &edge.dependent_id)? else {
                continue;
            };
            if dependent.deleted_at.is_some() || dependent.status.is_terminal() {
                continue;
            }
            via_engine_path(
                verb,
                crate::dep_helpers::add_dependency_edge_in_tx_with_attribution(
                    pending,
                    conn,
                    &edge.dependent_id,
                    &replacement.id,
                    &edge.relation,
                    &now,
                    WriteAttribution {
                        actor,
                        provenance: None,
                    },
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
        accounting_item: Some(accounting_item),
    })
}
