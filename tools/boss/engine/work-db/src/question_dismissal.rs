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
        let order = select_open_question_by_item_order_sql();
        let question = tx
            .query_row(
                &format!(
                    "{OPERATOR_QUESTION_RECORD_SELECT}
                WHERE (id = ?1 OR work_item_id = ?1) AND (?2 IS NULL OR id = ?2)
                ORDER BY {order} LIMIT 1"
                ),
                params![id, question_id],
                map_question,
            )
            .optional()?
            .ok_or(OperatorQuestionError::NotFound)?;
        let mut task = query_task(&tx, &question.work_item_id)?
            .filter(|task| task.deleted_at.is_none())
            .ok_or(OperatorQuestionError::NotFound)?;
        if question.status == OperatorQuestionStatus::Dismissed {
            project_for_work_item_updated(&tx, &mut task, "dismiss_operator_question");
            return Ok(OperatorAnswerOutcome::unchanged(task_to_item(task)));
        }
        if question.status != OperatorQuestionStatus::Open {
            return Err(OperatorQuestionError::Conflict {
                state: if question.status == OperatorQuestionStatus::Answered {
                    "answered"
                } else {
                    "withdrawn"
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
        let design = crate::design_question_cards::is_open_design_question(&tx, &question.question.id)?;
        if !design
            && !candidate_raise
            && !origin_gap
            && !plan_escalation
            && (task.status != TaskStatus::Blocked
                || task.blocked_reason.as_deref() != Some("awaiting_operator_answer"))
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
        let mut pending = PendingEvents::new();
        if design {
            crate::design_question_cards::dismiss_question_in_tx(
                &tx,
                &mut pending,
                &question.question.id,
                actor,
                note,
            )?;
            let queued = crate::gatekeeper::snapshot_queued_questions_for_item_in_tx(&tx, &task.id)?;
            if !queued.is_empty() {
                crate::gatekeeper::restore_and_promote_queued_questions_in_tx(
                    &tx,
                    &mut pending,
                    &task.id,
                    &queued,
                    &now,
                )?;
            }
        } else if candidate_raise {
            crate::candidate_review::dismiss_raise_in_tx(&tx, &question.question.id, &task.id)?;
        } else if origin_gap {
            crate::origin_gaps::dismiss_question_in_tx(&tx, &question.question.id, note, actor, &now)?;
        } else {
            crate::project_plans::dismiss_escalation_in_tx(&tx, &question.question.id, note, actor, &now)?;
            if !matches!(task.status, TaskStatus::Done | TaskStatus::Archived) {
                let basis = crate::task_status_audit::compose_basis("operator_question_dismissed", provenance);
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
        let mut touched_work_item_ids = crate::question_dedup::dismiss_linked_items_in_tx(
            &mut pending,
            &tx,
            &question.question.id,
            note,
            actor,
            provenance,
            &now,
        )?;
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
