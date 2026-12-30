//! What a client needs to know about a stored question card to describe what
//! each answer will do before the owner sends one.

use super::*;
use boss_protocol::{AnswerAction, AnswerCardKind, OperatorAnswerType, OperatorQuestion};

/// Something the answer transaction does for a particular answer that neither
/// the card kind, the option dispositions nor the bound actions say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerConsequence {
    /// Archives the follow-up tasks filed for the deferred work.
    ArchivesFollowups,
    /// Lets a standing merge request proceed if no finding stays in scope.
    AllowsMerge,
    /// Marks the item done.
    ClosesItem,
}

/// The effects of one question card that its visible choices do not spell out.
#[derive(Debug)]
pub struct AnswerCard {
    pub kind: AnswerCardKind,
    /// Board changes bound to answers by the declaration that asked the
    /// question.
    pub actions: Vec<AnswerAction>,
    /// Answers, named as bound actions name them (`yes`/`no` or the option
    /// label as the client shows it), with what else choosing them does.
    pub consequences: Vec<(String, AnswerConsequence)>,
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
        let (work_item_id, proposal_id, question_json, complete_on_yes): (String, Option<String>, String, bool) = conn
            .query_row(
                "SELECT work_item_id, proposal_id, question_json, complete_item_on_yes
                 FROM operator_questions WHERE id = ?1",
                [question_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let question: OperatorQuestion = serde_json::from_str(&question_json)?;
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
        let consequences = answer_consequences(&conn, &task, &question.answer_type, complete_on_yes)?;
        Ok(AnswerCard {
            kind,
            actions,
            consequences,
        })
    }
}

/// Mirrors the branches of the answer transaction that archive follow-ups,
/// release a merge or close the item.
fn answer_consequences(
    conn: &Connection,
    task: &Task,
    answer_type: &OperatorAnswerType,
    complete_on_yes: bool,
) -> Result<Vec<(String, AnswerConsequence)>> {
    let mut consequences = Vec::new();
    match answer_type {
        OperatorAnswerType::YesNo if complete_on_yes => {
            consequences.push(("yes".to_owned(), AnswerConsequence::ClosesItem));
        }
        OperatorAnswerType::PerItemChoice { .. } if crate::review_scope_gate::is_scope_gate_item(task) => {
            let root = crate::review_scope_gate::parse_cycle_root_from_created_via(&task.created_via)
                .context("scope-gate item is missing cycle-root provenance")?;
            if crate::merge_intent::active_wait(conn, root, None)?.is_some() {
                // Either answer can leave no finding in scope.
                for choice in [
                    crate::review_scope_gate::CHOICE_OUT_OF_SCOPE,
                    crate::review_scope_gate::CHOICE_FOLLOW_UP,
                ] {
                    consequences.push((choice.to_owned(), AnswerConsequence::AllowsMerge));
                }
            }
        }
        OperatorAnswerType::PerItemChoice { choices, .. } | OperatorAnswerType::MultipleChoice { choices, .. }
            if crate::finding_confirmation::is_scope_answer_type(answer_type) =>
        {
            for choice in choices {
                if crate::finding_confirmation::is_scope_reject_answer(choice) {
                    let shown = crate::finding_confirmation::present_choice_label(choice);
                    consequences.push((shown.to_owned(), AnswerConsequence::ArchivesFollowups));
                }
            }
        }
        _ => {}
    }
    Ok(consequences)
}
