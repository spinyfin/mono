//! Dismissal closes a question without granting any of its authorizations.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Close the selected question atomically with its human hold. A question id
    /// supplied alongside a task id must belong to that task, including on retry.
    pub fn dismiss_operator_question_from(
        &self,
        id: &str,
        question_id: Option<&str>,
        note: Option<&str>,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<OperatorAnswerOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let question = crate::question_lookup::resolve_target_operator_question(&tx, id, question_id)?;
        let mut task = query_task(&tx, &question.work_item_id)?
            .filter(|task| task.deleted_at.is_none())
            .ok_or(OperatorQuestionError::NotFound)?;
        if question.status == OperatorQuestionStatus::Dismissed {
            project_for_work_item_updated(&tx, &mut task, "dismiss_operator_question");
            return Ok(OperatorAnswerOutcome::unchanged(task_to_item(task)));
        }
        if question.status != OperatorQuestionStatus::Open {
            return Err(OperatorQuestionError::Conflict {
                state: match question.status {
                    OperatorQuestionStatus::PendingGatekeeper => "pending_gatekeeper",
                    OperatorQuestionStatus::Answered => "answered",
                    _ => "withdrawn",
                }
                .into(),
                answer: question.answer,
            }
            .into());
        }
        if crate::left_out_work::is_leftover_question(&tx, &question.question.id)? {
            return Err(OperatorQuestionError::ValidationFailed {
                message: "choose what happens to the left-out work; this question cannot be dismissed".into(),
            }
            .into());
        }
        let candidate_raise = crate::candidate_review::is_open_raise_question(&tx, &question.question.id)?;
        let origin_gap = crate::origin_gaps::is_open_gap_question(&tx, &question.question.id)?;
        let plan_escalation = crate::project_plans::is_open_plan_escalation_question(&tx, &question.question.id)?;
        if !candidate_raise
            && !origin_gap
            && !plan_escalation
            && !crate::question_lookup::task_accepts_open_question_resolution(&task)
        {
            return Err(OperatorQuestionError::Conflict {
                state: task.status.to_string(),
                answer: None,
            }
            .into());
        }
        let dismissed_plan_escalation =
            crate::project_plans::open_project_plan_escalation_for_target_in_tx(&tx, &question.question.id)?;
        let now = now_string();
        let dismissal = boss_protocol::OperatorQuestionDismissal {
            by: actor.into(),
            at: now.clone(),
            note: note.map(str::to_owned),
        };
        let changed = tx.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'dismissed', dismissal_json = ?2
             WHERE id = ?1 AND status = 'open'",
            params![question.question.id, serde_json::to_string(&dismissal)?],
        )?;
        anyhow::ensure!(changed == 1, "question dismissal lost inside its transaction");
        let basis = crate::task_status_audit::compose_basis("operator_question_dismissed", provenance);
        if candidate_raise {
            crate::candidate_review::dismiss_raise_in_tx(&tx, &question.question.id, &task.id)?;
        } else if origin_gap {
            crate::origin_gaps::dismiss_question_in_tx(&tx, &question.question.id, note, actor, &now)?;
        } else {
            crate::project_plans::dismiss_escalation_in_tx(&tx, &question.question.id, note, actor, &now)?;
            // A plan escalation keeps the item's status: record the dismissal on
            // it unless another question still holds the item for the owner.
            if plan_escalation
                && !matches!(task.status, TaskStatus::Done | TaskStatus::Archived)
                && !crate::question_lookup::item_has_open_operator_question(&tx, &task.id)?
            {
                crate::task_status_audit::execute(
                    &tx,
                    &basis,
                    actor,
                    "UPDATE tasks SET blocked_reason = 'question_dismissed', blocked_detail = ?2,
                     autostart = 0, last_status_actor = ?3, updated_at = ?4
                     WHERE id = ?1 AND status NOT IN ('done', 'archived')",
                    params![task.id, note, actor, now],
                )?;
            }
        }
        let mut pending = PendingEvents::new();
        let mut touched_work_item_ids = crate::question_dedup::dismiss_linked_items_in_tx(
            &mut pending,
            &tx,
            &question.question.id,
            note,
            actor,
            provenance,
            &now,
        )?;
        let preserve_live_execution = matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
            && crate::question_lookup::non_terminal_execution_for_item(&tx, &task.id)?.is_some();
        // Candidate Raises and origin gaps do not own the origin item's worker hold;
        // plan escalations are recorded above.
        if !candidate_raise
            && !origin_gap
            && !plan_escalation
            && !preserve_live_execution
            && !matches!(task.status, TaskStatus::Done | TaskStatus::Archived)
        {
            if crate::question_lookup::item_has_open_operator_question(&tx, &task.id)? {
                let remaining_detail = crate::question_lookup::open_question_blocked_detail(&tx, &task.id)?;
                crate::task_status_audit::execute(
                    &tx,
                    &basis,
                    actor,
                    "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer',
                     blocked_detail = COALESCE(?2, blocked_detail), autostart = 0, last_status_actor = ?3,
                     updated_at = ?4 WHERE id = ?1",
                    params![task.id, remaining_detail, actor, now],
                )?;
            } else {
                crate::task_status_audit::execute(
                    &tx,
                    &basis,
                    actor,
                    "UPDATE tasks SET status = 'blocked', blocked_reason = 'question_dismissed', blocked_detail = ?2,
                     autostart = 0, last_status_actor = ?3, updated_at = ?4 WHERE id = ?1",
                    params![task.id, note, actor, now],
                )?;
            }
        }
        if crate::merge_intent_decision::is_merge_intent_decision_item(&task) {
            touched_work_item_ids.extend(self.dismiss_merge_intent_decision_in_tx(
                &mut pending,
                &tx,
                &task,
                actor,
                provenance,
            )?);
        }
        crate::deferred_scope_owner_gate::raise_pending_major_deferrals_after_question_close(
            &tx,
            &mut pending,
            &task.id,
        )?;
        let dismiss_basis = crate::task_status_audit::compose_basis("operator_question_dismissed", provenance);
        let _ = crate::parent_revision_reconcile::reconcile_parent_in_review_for_active_revision_in_tx(
            &mut pending,
            &tx,
            &task.id,
            actor,
            &dismiss_basis,
            crate::parent_revision_reconcile::ParentRevisionReconcileMode::QuestionDismissal,
        )?;
        let mut updated = query_task(&tx, &task.id).require("task", &task.id)?;
        project_for_work_item_updated(&tx, &mut updated, "dismiss_operator_question");
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        let mut outcome = OperatorAnswerOutcome::unchanged(task_to_item(updated));
        outcome.touched_work_item_ids = touched_work_item_ids;
        outcome.dismissed_plan_escalation = dismissed_plan_escalation;
        Ok(outcome)
    }
}
