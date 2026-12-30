//! What a client needs to know about a stored question card to describe what
//! each answer will do before the owner sends one.

use super::*;
use boss_protocol::{AnswerAction, AnswerCardKind};

/// The effects of one question card that its visible choices do not spell out.
#[derive(Debug)]
pub struct AnswerCard {
    pub kind: AnswerCardKind,
    /// Board changes bound to answers by the declaration that asked the
    /// question.
    pub actions: Vec<AnswerAction>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Whether `question_id` names a stored operator question, in any state.
    /// Unlike the answer path's lookup this never matches a work item id.
    pub fn operator_question_exists(&self, question_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE id = ?1)",
            [question_id],
            |row| row.get(0),
        )?)
    }

    /// The card behind `question_id`. Bound actions come from the question's
    /// own declaration, the one the answer transaction applies. Errors when
    /// the card cannot be read, so callers can treat its effects as unknown.
    pub fn answer_card(&self, question_id: &str) -> Result<AnswerCard> {
        let conn = self.connect()?;
        let (work_item_id, proposal_id): (String, Option<String>) = conn.query_row(
            "SELECT work_item_id, proposal_id FROM operator_questions WHERE id = ?1",
            [question_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let payload: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals WHERE id = ?1 AND kind = 'run_done'",
                [proposal_id],
                |row| row.get(0),
            )
            .optional()?;
        let actions = match payload {
            Some(payload) => boss_protocol::run_done_answer_actions(&payload).map_err(anyhow::Error::msg)?,
            None => Vec::new(),
        };
        let task = query_task(&conn, &work_item_id)?.context("the question's work item is missing")?;
        let kind = if crate::merge_intent_decision::is_merge_intent_decision_item(&task) {
            AnswerCardKind::MergeDecision {
                merge_label: crate::merge_intent_decision::CHOICE_MERGE_PR,
                leave_label: crate::merge_intent_decision::CHOICE_LEAVE_IN_REVIEW,
            }
        } else if crate::question_dedup::is_forwarded_followup_card(&conn, &work_item_id, question_id)? {
            AnswerCardKind::ForwardedFollowup {
                design_project: task.kind == TaskKind::Design && task.project_id.is_some(),
            }
        } else {
            AnswerCardKind::Plain
        };
        Ok(AnswerCard { kind, actions })
    }
}
