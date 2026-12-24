//! Background coordinator follow-up triage (`accept`, `reject`, `forward`).
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Triage one pending follow-up proposal (`atn_…` or `prp_…`) inside
    /// an evaluating `followup_proposals` gatekeeper event.
    ///
    /// - `Accept`: creates a parked (`autostart = false`) task/chore through
    ///   the shared batch-accept helper (`create_followup_task_for_member_in_tx`),
    ///   including duplicate detection, origin/proposal provenance, product/project
    ///   placement, unfinished-source gating, and effort/reasoning classification.
    /// - `Reject`: marks the attention member dismissed and stamps the
    ///   `worker_proposals` row `rejected` (`decided_by = 'coordinator'`) with
    ///   the recorded reason visible via `boss propose --list` / `followup-task --list`
    ///   and the attention group.
    /// - `Forward`: validates the rewritten card and raises it on a dedicated
    ///   parked decision-card item linked to the proposal so the human makes
    ///   the judgment call without disturbing the originating task.
    pub fn triage_followup_proposal(
        &self,
        binding: &GatekeeperBinding,
        member_id: &str,
        action: GatekeeperFollowupAction,
    ) -> Result<FollowupTriageOutcome> {
        let (group, members, created_task_id) = self.gatekeeper_transaction(binding, |tx, pending, event| {
            let group_id = followup_event_group_id(event)?;
            let group = crate::attentions::load_attention_group_in_tx(tx, &group_id)?
                .ok_or_else(|| refuse(Refusal::Scope, "The follow-up attention group no longer exists."))?;
            if group.kind != "followup" || matches!(group.state.as_str(), "actioned" | "dismissed") {
                return Err(refuse(
                    Refusal::InvalidResolution,
                    format!("Follow-up attention group {} is already {}.", group.id, group.state),
                ));
            }
            let members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
            let member = members
                .iter()
                .find(|m| m.id == member_id || m.source_proposal_id.as_deref() == Some(member_id))
                .cloned()
                .ok_or_else(|| {
                    refuse(
                        Refusal::Scope,
                        format!("Proposal `{member_id}` is not a member of follow-up group {}.", group.id),
                    )
                })?;
            if member.answer_state != "open" {
                return Err(refuse(
                    Refusal::InvalidResolution,
                    format!("Follow-up proposal `{member_id}` has already been decided ({}).", member.answer_state),
                ));
            }
            let origin = query_task(tx, &event.work_item_id)?
                .filter(|t| t.deleted_at.is_none())
                .ok_or_else(|| refuse(Refusal::Scope, "Originating work item is unavailable."))?;
            let now = now_string();

            match action {
                GatekeeperFollowupAction::Accept {
                    mut overrides,
                    reason,
                    shape,
                } => {
                    crate::followup_shape::validate_shape(&shape)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let routed = crate::bg_cross_product_target::route_followup_acceptance(
                        tx,
                        &event.product_id,
                        &mut overrides,
                    )?;
                    let normalized = crate::followup_shape::normalize(tx, &member, &origin, &mut overrides, &shape)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let shape_summary = normalized.summary;
                    let reason = Some(format!("{}; {shape_summary}", reason.as_deref().unwrap_or("accepted")));
                    let unfinished_source = crate::attentions::resolve_unfinished_source_in_tx(
                        tx,
                        &origin,
                        self.pr_state_checker.as_ref(),
                    )?;
                    let (created, decision_reason) = crate::attentions::create_followup_task_for_member_in_tx(
                        tx,
                        crate::attentions::FollowupCreationContext {
                            origin: &origin,
                            unfinished_source: unfinished_source.as_ref(),
                            actor: ACTOR,
                            provenance: Some(&event.id),
                        },
                        &member,
                        &overrides,
                        crate::attentions::FollowupAcceptMode::BackgroundCoordinator {
                            reason: reason.as_deref(),
                        },
                    )
                    .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    tx.execute(
                        "UPDATE attentions
                         SET answer_state = 'answered', answered_at = ?2, answer_actor = ?3
                         WHERE id = ?1",
                        params![member.id, now, ACTOR],
                    )?;
                    let updated_group = crate::attentions::sync_followup_group_after_triage_in_tx(
                        tx,
                        &group.id,
                        Some(&created),
                        None,
                        &now,
                    )?;
                    let updated_members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
                    stage_task_board_change(pending, tx, &created.id)?;
                    let summary = format!(
                        "Accepted follow-up {:?} as {} (autostart off); {shape_summary}",
                        created.name,
                        created.short_label()
                    );
                    let mut detail = serde_json::json!({
                        "summary": summary,
                        "group_id": group.id,
                        "attention_id": member.id,
                        "proposal_id": member.source_proposal_id,
                        "created_task_id": created.id,
                        "decision_reason": decision_reason,
                        "overrides": overrides,
                        "shape": shape,
                    });
                    if let Some(target) = routed.as_ref() {
                        crate::bg_cross_product_target::record_routed_target(
                            tx,
                            &event.id,
                            &event.work_item_id,
                            target,
                            &created.id,
                            &mut detail,
                        )?;
                    }
                    let created_id = created.id.clone();
                    Ok((
                        (updated_group, updated_members, Some(created_id.clone())),
                        Kind::CreateFollowup,
                        created_id,
                        detail,
                    ))
                }
                GatekeeperFollowupAction::Reject { reason } => {
                    let trimmed = reason.trim();
                    if trimmed.is_empty() || trimmed.len() > 4096 {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "Rejecting a follow-up proposal requires a non-empty reason (at most 4 KiB).",
                        ));
                    }
                    tx.execute(
                        "UPDATE attentions
                         SET answer_state = 'dismissed', answer = ?2, answered_at = ?3, answer_actor = ?4
                         WHERE id = ?1",
                        params![member.id, trimmed, now, ACTOR],
                    )?;
                    crate::proposals::mark_followup_proposal_decided_in_tx(
                        tx,
                        member.source_proposal_id.as_deref(),
                        None,
                        trimmed,
                        boss_protocol::ProposalDecider::Coordinator,
                    )?;
                    let updated_group = crate::attentions::sync_followup_group_after_triage_in_tx(
                        tx,
                        &group.id,
                        None,
                        Some(trimmed),
                        &now,
                    )?;
                    let updated_members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
                    let label = member.proposed_name.as_deref().unwrap_or(&member.id);
                    let summary = format!("Rejected follow-up {label:?}: {trimmed}");
                    let target_id = member.source_proposal_id.clone().unwrap_or_else(|| member.id.clone());
                    let detail = serde_json::json!({
                        "summary": summary,
                        "group_id": group.id,
                        "attention_id": member.id,
                        "proposal_id": member.source_proposal_id,
                        "reason": trimmed,
                    });
                    Ok((
                        (updated_group, updated_members, None),
                        Kind::RejectFollowupProposal,
                        target_id,
                        detail,
                    ))
                }
                GatekeeperFollowupAction::Forward {
                    mut question,
                    mut overrides,
                    shape,
                } => {
                    let normalized = crate::followup_shape::normalize(tx, &member, &origin, &mut overrides, &shape)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let shape_summary = normalized.summary;
                    let shape_note = if normalized.work_kind == "project" {
                        format!(
                            "This work needs a project with a design seed and ordered PRs (estimated {} PRs and {} changed files; target {} files per PR). Yes keeps the project and its design seed in the backlog; No declines them.",
                            normalized.pr_count, shape.estimated_file_count, shape.single_pr_file_target
                        )
                    } else {
                        format!(
                            "This work fits one PR (estimated {} changed files); the recommended container is a {}.",
                            shape.estimated_file_count, normalized.work_kind
                        )
                    };
                    question.explanation =
                        question
                            .explanation
                            .replacen("Context:", &format!("Context:\n{shape_note}"), 1);
                    if overrides
                        .product_id
                        .as_deref()
                        .is_some_and(|pid| pid != event.product_id)
                    {
                        return Err(refuse(
                            Refusal::Scope,
                            "Forwarded follow-up cards must stay in the event's product.",
                        ));
                    }
                    boss_protocol::validate_gatekeeper_card(&question)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err))?;
                    if !matches!(question.answer_type, OperatorAnswerType::YesNo) {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "A forwarded follow-up card must ask a yes/no decision.",
                        ));
                    }
                    let unfinished_source = crate::attentions::resolve_unfinished_source_in_tx(
                        tx,
                        &origin,
                        self.pr_state_checker.as_ref(),
                    )?;
                    let (card_task, forward_reason) = crate::attentions::create_followup_task_for_member_in_tx(
                        tx,
                        crate::attentions::FollowupCreationContext {
                            origin: &origin,
                            unfinished_source: unfinished_source.as_ref(),
                            actor: ACTOR,
                            provenance: Some(&event.id),
                        },
                        &member,
                        &overrides,
                        crate::attentions::FollowupAcceptMode::BackgroundCoordinatorForwardCard,
                    )
                    .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let question_id = next_id("oq");
                    tx.execute(
                        "INSERT INTO operator_questions
                         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes)
                         VALUES (?1, ?2, NULL, ?3, ?4, 'open', ?5, ?6, 0)",
                        params![
                            question_id,
                            card_task.id,
                            member.source_proposal_id,
                            serde_json::to_string(&question)?,
                            now,
                            event.id,
                        ],
                    )?;
                    tx.execute(
                        "UPDATE followup_materializations SET question_id = ?2 WHERE attention_id = ?1",
                        params![member.id, question_id],
                    )?;
                    publish_card(tx, &card_task.id, &question.text, &now)?;
                    let forward_marker = format!("forwarded_to_human:{question_id}");
                    tx.execute(
                        "UPDATE attentions
                         SET answer_state = 'skipped', answer = ?2, answered_at = ?3, answer_actor = ?4
                         WHERE id = ?1",
                        params![member.id, forward_marker, now, ACTOR],
                    )?;
                    let updated_group = crate::attentions::sync_followup_group_after_triage_in_tx(
                        tx,
                        &group.id,
                        None,
                        Some("forwarded_to_human"),
                        &now,
                    )?;
                    let updated_members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
                    stage_task_board_change(pending, tx, &card_task.id)?;
                    let summary = format!(
                        "Forwarded follow-up {:?} as human decision card ({question_id}); {shape_summary}",
                        card_task.name
                    );
                    let detail = serde_json::json!({
                        "summary": summary,
                        "group_id": group.id,
                        "attention_id": member.id,
                        "proposal_id": member.source_proposal_id,
                        "question_id": question_id,
                        "card_task_id": card_task.id,
                        "question": question,
                        "decision_reason": forward_reason,
                        "overrides": overrides,
                        "shape": shape,
                    });
                    let card_task_id = card_task.id.clone();
                    Ok((
                        (updated_group, updated_members, Some(card_task_id.clone())),
                        Kind::RaiseCard,
                        card_task_id,
                        detail,
                    ))
                }
            }
        })?;
        Ok(FollowupTriageOutcome {
            detail: self.gatekeeper_event_detail(&binding.event_id)?,
            group,
            members,
            created_task_id,
        })
    }
}
