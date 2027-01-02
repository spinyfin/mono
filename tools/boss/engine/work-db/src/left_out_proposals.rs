//! Shared candidate intake and decisions for routine and major deferrals.
use super::*;
use crate::candidate_tasks::{CandidateIntakeOutcome, candidate_origins_in_tx};
use boss_protocol::DeferredScopeProposalPayload;

pub(crate) fn intake(
    tx: &Connection,
    execution_id: &str,
    proposal_id: &str,
    payload: &DeferredScopeProposalPayload,
) -> Result<CandidateIntakeOutcome> {
    let execution = crate::query_execution(tx, execution_id)?.context("unknown execution")?;
    let marker_line = payload.marker_line();
    let trimmed_summary = payload.summary.trim();
    let name = if trimmed_summary.starts_with("Deferred: ") {
        crate::workitems::truncate_chars(trimmed_summary, 110)
    } else {
        format!("Deferred: {}", crate::workitems::truncate_chars(trimmed_summary, 100))
    };
    let finding_line = payload
        .finding
        .as_deref()
        .map(|id| format!("**Review finding:** `{id}`\n\n"))
        .unwrap_or_default();
    let description = format!(
        "{finding_line}**Deferred:** {}\n\n**Reason:** {}\n\n---\nRecorded by execution `{execution_id}` (`{proposal_id}`).\n\nMarker (verbatim):\n\n```\n{marker_line}\n```",
        payload.summary.trim(),
        payload.reason.trim(),
    );
    let intake = crate::candidate_tasks::CandidateIntake::builder()
        .source_key(crate::deferred_scope::deferral_candidate_source_key(
            proposal_id,
            payload.finding.as_deref(),
        ))
        .work_item_id(&execution.work_item_id)
        .name(name)
        .description(description)
        .rationale(payload.reason.trim())
        .build();
    let outcome = crate::candidate_tasks::intake_candidate_in_transaction(tx, &intake)?;
    if let CandidateIntakeOutcome::Created(id) | CandidateIntakeOutcome::Merged(id) = &outcome {
        crate::left_out_work::store_proposed_outcome(tx, id, payload)?;
    }
    Ok(outcome)
}

pub(crate) fn candidate_for_proposal(conn: &Connection, proposal_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT candidate_id FROM candidate_origins WHERE source_key = ?1",
            [crate::deferred_scope::deferral_candidate_source_key(proposal_id, None)],
            |row| row.get(0),
        )
        .optional()?)
}

fn major_later_payload(conn: &Connection, proposal_id: &str) -> Result<Option<DeferredScopeProposalPayload>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM worker_proposals WHERE id = ?1",
            [proposal_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let payload: DeferredScopeProposalPayload = serde_json::from_str(&raw)?;
    Ok((payload.category == Some(boss_protocol::DeferredScopeCategory::Later)).then_some(payload))
}

pub(crate) fn prepare_major_payload(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    payload: &DeferredScopeProposalPayload,
) -> Result<CandidateIntakeOutcome> {
    let outcome = intake(conn, execution_id, proposal_id, payload)?;
    if let CandidateIntakeOutcome::PreviouslyRejected(id) = &outcome {
        let execution = crate::query_execution(conn, execution_id)?.context("unknown execution")?;
        let source_key = crate::deferred_scope::deferral_candidate_source_key(proposal_id, None);
        crate::left_out_work::add_origin_in_tx(conn, id, &source_key, &execution.work_item_id)?;
    }
    Ok(outcome)
}

pub(crate) fn prepare_major(conn: &Connection, execution_id: &str, proposal_id: &str) -> Result<()> {
    if !crate::left_out_work::enabled(conn)? {
        return Ok(());
    }
    if let Some(payload) = major_later_payload(conn, proposal_id)? {
        prepare_major_payload(conn, execution_id, proposal_id, &payload)?;
    }
    Ok(())
}

pub(crate) fn decorate_major(
    conn: &Connection,
    question: &mut boss_protocol::OperatorQuestion,
    scopes: &[crate::deferred_scope_owner_gate::MajorDeferralScope],
) -> Result<()> {
    if !crate::left_out_work::enabled(conn)? {
        return Ok(());
    }
    let mut proposals = Vec::new();
    let mut recommendations = Vec::new();
    for scope in scopes {
        let Some(id) = candidate_for_proposal(conn, &scope.proposal_id)? else {
            continue;
        };
        let mut items = vec![boss_protocol::OperatorChoiceItem::plain(
            &id,
            crate::left_out_work::follow_up_title(&scope.summary),
        )];
        let origin = candidate_origins_in_tx(conn, &id)?
            .into_iter()
            .next()
            .context("candidate has no origin")?;
        crate::left_out_work::decorate_leftover_items(conn, &origin.work_item_id, &mut items)?;
        let item = &items[0];
        recommendations.push(item.recommendation.clone().unwrap_or_default());
        proposals.push(format!(
            "{}: {}",
            item.label,
            item.scope_deferral.as_ref().context("missing effects")?.choice_effects[0]
        ));
    }
    if !proposals.is_empty() {
        question.explanation = question.explanation
            .replace("Keeps what shipped and files the deferred remainder as a follow-up item.", &proposals.join("\n"))
            .replace("Keeps what shipped and accepts the reduced scope with no follow-up.", "Keeps what shipped, drops the remaining work, and records that decision.")
            .replace("Decide whether to finish the remaining scope in this pull request, split it into a follow-up, or accept the reduced scope permanently.", &recommendations.join("\n"));
    }
    Ok(())
}

/// Preserve undecided work without treating an engine observation as an owner answer.
pub(crate) fn preserve_major(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution: &str,
    proposal: &str,
    marker: &str,
) -> Result<Option<String>> {
    if crate::left_out_work::enabled(conn)? {
        let run = crate::query_execution(conn, execution)?.context("execution missing")?;
        let root = crate::chain_helpers::chain_root(conn, &run.work_item_id)?;
        let available = crate::query_task(conn, &root)?
            .is_some_and(|origin| origin.deleted_at.is_none() && origin.status != TaskStatus::Archived);
        if available
            && let Some(payload) = major_later_payload(conn, proposal)?
            && let CandidateIntakeOutcome::DuplicateTask(id) =
                prepare_major_payload(conn, execution, proposal, &payload)?
        {
            return Ok(Some(id));
        }
        if let Some(id) = candidate_for_proposal(conn, proposal)? {
            let candidate = crate::candidate_tasks::get_candidate_in_tx(conn, &id)?.context("candidate missing")?;
            if candidate.accepted_task_id.is_some() {
                return Ok(candidate.accepted_task_id);
            }
            // An owner's drop is final, including when its origin disappears.
            // Deleting the last origin closes a candidate automatically; that
            // closure is not an owner's decision to drop the remaining work.
            let closed_by_decision = candidate
                .closure_reason
                .as_deref()
                .is_some_and(|reason| reason != "origins_deleted");
            if candidate.state == "rejected" || closed_by_decision || available {
                return Ok(None);
            }
        }
    }
    // An unavailable origin cannot host a decision card. Retain the legacy
    // held follow-up, whose autostart is disabled until triage decides.
    Ok(Some(
        crate::deferred_scope::create_followup_in_tx(conn, Some(pending), execution, proposal, marker)?.id,
    ))
}

pub(crate) fn file_major(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution: &str,
    proposal: &str,
    marker: &str,
    actor: &str,
) -> Result<Option<String>> {
    if crate::left_out_work::enabled(conn)? {
        prepare_major(conn, execution, proposal)?;
        if let Some(id) = candidate_for_proposal(conn, proposal)? {
            crate::left_out_work::file_saved_in_tx(pending, conn, &id, actor)?;
            return Ok(crate::candidate_tasks::get_candidate_in_tx(conn, &id)?
                .and_then(|candidate| candidate.accepted_task_id));
        }
    }
    if crate::left_out_work::enabled(conn)?
        && let Some(payload) = major_later_payload(conn, proposal)?
        && let CandidateIntakeOutcome::DuplicateTask(id) = intake(conn, execution, proposal, &payload)?
    {
        return Ok(Some(id));
    }
    Ok(Some(
        crate::deferred_scope::create_followup_in_tx(conn, Some(pending), execution, proposal, marker)?.id,
    ))
}

pub(crate) fn drop_major(conn: &Connection, pending: &mut PendingEvents, proposal: &str, actor: &str) -> Result<()> {
    if crate::left_out_work::enabled(conn)?
        && let Some(id) = candidate_for_proposal(conn, proposal)?
    {
        crate::left_out_work::drop_candidate_in_tx(pending, conn, &id, actor)?;
    }
    Ok(())
}
