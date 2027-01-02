//! Sequential card projection for durable design question groups.
use super::*;
use crate::event_publish::PendingEvents;
use crate::design_questions::{open_design_group_id};
use boss_protocol::{OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion};
use rusqlite::{Connection, params};
pub(crate) const QUESTION_KIND_DESIGN: &str = "design";

pub(crate) fn is_open_design_question(tx: &Connection, question_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE id = ?1 AND status = 'open'
               AND COALESCE(question_kind, 'worker') = ?2
         )",
        params![question_id, QUESTION_KIND_DESIGN],
        |row| row.get(0),
    )?)
}

fn is_design_question(tx: &Connection, question_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE id = ?1 AND COALESCE(question_kind, 'worker') = ?2
         )",
        params![question_id, QUESTION_KIND_DESIGN],
        |row| row.get(0),
    )?)
}

/// Record the owner's answer on the matching attention member and project
/// the next unanswered question. Returns false when `question_id` is not a
/// current design card.
pub(crate) fn answer_question_in_tx(
    pending: &mut PendingEvents,
    tx: &Connection,
    question_id: &str,
    answer: &OperatorAnswer,
    actor: &str,
    now: &str,
) -> Result<bool> {
    let _ = now;
    // The answer path marks the operator_question row answered before this
    // runs, so match on kind rather than open status.
    if !is_design_question(tx, question_id)? {
        return Ok(false);
    }
    let Some(member_id) = member_id_for_question(tx, question_id)? else {
        return Ok(false);
    };
    let value = match answer {
        OperatorAnswer::YesNo { value } => if *value { "yes" } else { "no" }.to_owned(),
        OperatorAnswer::MultipleChoice { value } => value.clone(),
        OperatorAnswer::Prompt { value } => value.clone(),
        _ => return Ok(false),
    };
    crate::attentions::set_member_answer_state_in_tx(tx, &member_id, "answered", Some(value), actor, None)?;
    let work_item_id: String = tx.query_row(
        "SELECT work_item_id FROM operator_questions WHERE id = ?1",
        [question_id],
        |row| row.get(0),
    )?;
    project_next_in_tx(tx, pending, &work_item_id, None)?;
    crate::stage_task_board_change(pending, tx, &work_item_id)?;
    Ok(true)
}

pub(crate) fn project_next_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
    execution_id: Option<&str>,
) -> Result<()> {
    if !crate::design_questions::cards_enabled(tx)? {
        return Ok(());
    }
    let already_open: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open'
               AND COALESCE(question_kind, 'worker') = ?2
         )",
        params![work_item_id, QUESTION_KIND_DESIGN],
        |row| row.get(0),
    )?;
    if already_open {
        return Ok(());
    }
    let Some(task) = query_task(tx, work_item_id)? else {
        return Ok(());
    };
    let Some(project_id) = task.project_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(());
    };
    let Some(group_id) = open_design_group_id(tx, project_id, work_item_id)? else {
        return Ok(());
    };
    let members = crate::attentions::members_in_tx(tx, &group_id)?;
    let Some(next) = members.iter().find(|member| member.answer_state == "open") else {
        return Ok(());
    };
    let Some(question) = operator_question_for_member(next)? else {
        return Ok(());
    };
    let execution_id = execution_id.map(str::to_owned);
    let id = next_id("oq");
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?7)",
        params![
            id,
            work_item_id,
            execution_id,
            next.source_proposal_id,
            serde_json::to_string(&question)?,
            now_string(),
            QUESTION_KIND_DESIGN
        ],
    )?;
    crate::stage_task_board_change(pending, tx, work_item_id)?;
    Ok(())
}

fn operator_question_for_member(member: &boss_protocol::Attention) -> Result<Option<OperatorQuestion>> {
    let prompt = member.prompt_text.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let Some(prompt) = prompt else {
        return Ok(None);
    };
    let heading = member.source_anchor.as_deref().unwrap_or("");
    let recommendation = member.rationale.as_deref().unwrap_or("");
    let explanation = format!("Context:\n{heading}\n\nRecommendation:\n{recommendation}");
    let answer_type = match member.question_type.as_deref() {
        Some("yes_no") => OperatorAnswerType::YesNo,
        Some("prompt") => OperatorAnswerType::Prompt,
        Some("multiple_choice") => {
            let choices: Vec<String> = member
                .choice_options
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            OperatorAnswerType::multiple_choice({
                let mut options = Vec::with_capacity(choices.len());
                for choice in choices {
                    options.push(OperatorChoiceOption::resume(choice));
                }
                options
            })
        }
        _ => return Ok(None),
    };
    Ok(Some(OperatorQuestion {
        text: prompt.to_owned(),
        answer_type,
        explanation,
    }))
}

fn member_id_for_question(tx: &Connection, question_id: &str) -> Result<Option<String>> {
    let proposal_id: Option<String> = tx.query_row(
        "SELECT proposal_id FROM operator_questions WHERE id = ?1",
        [question_id],
        |row| row.get(0),
    )?;
    if let Some(proposal_id) = proposal_id.as_deref().filter(|id| !id.is_empty()) {
        let found: Option<String> = tx
            .query_row(
                "SELECT id FROM attentions
                 WHERE source_proposal_id = ?1 AND answer_state = 'open'
                 ORDER BY ordinal ASC, id ASC LIMIT 1",
                [proposal_id],
                |row| row.get(0),
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    let (text, explanation): (String, String) = tx.query_row(
        "SELECT COALESCE(json_extract(question_json, '$.text'), ''),
                COALESCE(json_extract(question_json, '$.explanation'), '')
         FROM operator_questions WHERE id = ?1",
        [question_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let heading = heading_from_explanation(&explanation);
    Ok(tx
        .query_row(
            "SELECT id FROM attentions
             WHERE prompt_text = ?1 AND COALESCE(source_anchor, '') = ?2 AND answer_state = 'open'
             ORDER BY ordinal ASC, id ASC LIMIT 1",
            params![text, heading],
            |row| row.get(0),
        )
        .optional()?)
}

fn heading_from_explanation(explanation: &str) -> &str {
    let rest = explanation.strip_prefix("Context:\n").unwrap_or(explanation);
    rest.split("\n\nRecommendation:").next().unwrap_or(rest).trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_test_product, open_db};
    use boss_protocol::{
        CreateExecutionInput, CreateProjectInput, ExecutionKind, ExecutionStatus, OperatorQuestionView, ProposalKind,
        ProposalState, TaskStatus, WorkItemPatch, WorkerProposal,
    };

    fn fixture(db: &WorkDb) -> (Task, String) {
        let product = create_test_product(db);
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Design questions")
                    .build(),
            )
            .unwrap();
        let tasks = db.list_tasks(&product.id, Some(&project.id), None, false).unwrap();
        let design = tasks
            .into_iter()
            .find(|task| task.kind == TaskKind::Design)
            .expect("project seeds a design task");
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&design.id)
                    .kind(ExecutionKind::ProjectDesign)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        (design, execution.id)
    }

    fn submit(
        db: &WorkDb,
        design: &Task,
        execution_id: &str,
        key: &str,
        payload: DesignQuestionProposalPayload,
    ) -> WorkerProposal {
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &design.id,
            kind: ProposalKind::DesignQuestion,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: key,
        })
        .unwrap()
        .unwrap()
        .proposal
    }

    fn card(db: &WorkDb, design_id: &str) -> Option<OperatorQuestionView> {
        query_task(&db.connect().unwrap(), design_id)
            .unwrap()
            .unwrap()
            .operator_question
    }

    fn yes_no(heading: &str, prompt: &str) -> DesignQuestionProposalPayload {
        DesignQuestionProposalPayload {
            question_type: "yes_no".into(),
            prompt: prompt.into(),
            heading: heading.into(),
            recommendation: format!("Recommend a decision for {heading}."),
            choices: Vec::new(),
        }
    }

    #[test]
    fn each_question_kind_projects_onto_the_design_card() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);

        let yes = submit(
            &db,
            &design,
            &execution_id,
            "k-yes",
            yes_no("rollout", "Gate behind a flag?"),
        );
        assert_eq!(yes.state, ProposalState::Applied);
        let question = card(&db, &design.id).expect("yes/no card");
        assert_eq!(question.text, "Gate behind a flag?");
        assert!(matches!(question.answer_type, OperatorAnswerType::YesNo));
        assert!(question.explanation.contains("rollout"));
        assert!(question.explanation.contains("Recommend a decision for rollout."));
        db.answer_operator_question(&question.id, OperatorAnswer::YesNo { value: true })
            .unwrap();

        submit(
            &db,
            &design,
            &execution_id,
            "k-mc",
            DesignQuestionProposalPayload {
                question_type: "multiple_choice".into(),
                prompt: "One table or two?".into(),
                heading: "data-model".into(),
                recommendation: "One table.".into(),
                choices: vec!["one".into(), "two".into()],
            },
        );
        let question = card(&db, &design.id).expect("multiple-choice card");
        assert_eq!(question.text, "One table or two?");
        match &question.answer_type {
            OperatorAnswerType::MultipleChoice { choices, .. } => {
                assert_eq!(choices, &["one".to_owned(), "two".to_owned()]);
            }
            other => panic!("expected multiple choice, got {other:?}"),
        }
        db.answer_operator_question(&question.id, OperatorAnswer::MultipleChoice { value: "one".into() })
            .unwrap();

        submit(
            &db,
            &design,
            &execution_id,
            "k-prompt",
            DesignQuestionProposalPayload {
                question_type: "prompt".into(),
                prompt: "What timeout should we use?".into(),
                heading: "timeouts".into(),
                recommendation: "30s.".into(),
                choices: Vec::new(),
            },
        );
        let question = card(&db, &design.id).expect("prompt card");
        assert!(matches!(question.answer_type, OperatorAnswerType::Prompt));
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::Prompt {
                value: "30 seconds".into(),
            },
        )
        .unwrap();
        assert!(card(&db, &design.id).is_none());
    }

    #[test]
    fn chore_submission_is_rejected() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = crate::test_support::create_active_chore(&db, &product.id, "Not a design");
        let execution = crate::test_support::create_ready_chore_execution(&db, &chore);
        let proposal = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore,
                kind: ProposalKind::DesignQuestion,
                payload_json: &serde_json::to_string(&yes_no("rollout", "Gate behind a flag?")).unwrap(),
                idempotency_key: "chore-q",
            })
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, ProposalState::Rejected);
        assert!(proposal.decision_reason.unwrap_or_default().contains("design"));
    }

    #[test]
    fn several_answers_collect_into_one_resolved_group() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        submit(&db, &design, &execution_id, "a", yes_no("rollout", "Use a flag?"));
        submit(
            &db,
            &design,
            &execution_id,
            "b",
            yes_no("storage", "Keep the JSON reader?"),
        );
        let first = card(&db, &design.id).unwrap();
        db.answer_operator_question(&first.id, OperatorAnswer::YesNo { value: true })
            .unwrap();
        let second = card(&db, &design.id).unwrap();
        assert_ne!(first.id, second.id);
        db.answer_operator_question(&second.id, OperatorAnswer::YesNo { value: false })
            .unwrap();
        assert!(card(&db, &design.id).is_none());
        let ids = db.resolved_question_group_ids().unwrap();
        assert_eq!(ids.len(), 1, "both answers belong to one group: {ids:?}");
        let still_review = query_task(&db.connect().unwrap(), &design.id).unwrap().unwrap();
        assert_eq!(still_review.status, TaskStatus::InReview);
    }

    #[test]
    fn dropped_question_is_withdrawn() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        submit(&db, &design, &execution_id, "keep", yes_no("rollout", "Use a flag?"));
        submit(
            &db,
            &design,
            &execution_id,
            "drop",
            yes_no("storage", "Split the table?"),
        );
        let later = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&design.id)
                    .kind(ExecutionKind::ProjectDesign)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        submit(&db, &design, &later.id, "keep-later", yes_no("rollout", "Use a flag?"));
        db.withdraw_dropped_design_questions(&design.id, &[]).unwrap();
        let members = db
            .list_attention_groups(
                &design.product_id,
                design.project_id.as_deref(),
                None,
                Some("question"),
                None,
            )
            .unwrap();
        let group = &members[0];
        let attentions = db.list_attentions_for_group(&group.id).unwrap();
        let dropped = attentions
            .iter()
            .find(|member| member.prompt_text.as_deref() == Some("Split the table?"))
            .expect("dropped member");
        assert_eq!(dropped.answer_state, "withdrawn");
        let question = card(&db, &design.id).expect("kept question still on the card");
        assert_eq!(question.text, "Use a flag?");
    }

    #[test]
    fn kill_switch_off_stores_the_proposal_without_a_card() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        crate::placement_switch::set(&db, crate::flags::DESIGN_QUESTION_CARDS.name, false).unwrap();
        let proposal = submit(&db, &design, &execution_id, "off", yes_no("rollout", "Use a flag?"));
        assert_eq!(proposal.state, ProposalState::Applied);
        assert!(proposal.applied_ref.is_none());
        assert!(card(&db, &design.id).is_none());
    }

    #[test]
    fn json_then_propose_does_not_double_ask() {
        let (_dir, db) = open_db();
        let (design, execution_id) = fixture(&db);
        let project_id = design.project_id.clone().unwrap();
        let slug = db.get_project(&project_id).unwrap().slug;
        let doc_path = format!("docs/designs/{slug}.md");
        db.reconcile_attentions(vec![
            CreateAttentionInput::builder()
                .kind("question")
                .association_project_id(&project_id)
                .source_kind("design_doc")
                .source_task_id(&design.id)
                .source_doc_path(&doc_path)
                .question_type("yes_no")
                .prompt_text("Use a flag?")
                .source_anchor("rollout")
                .build(),
        ])
        .unwrap();
        assert!(card(&db, &design.id).is_none(), "JSON-only stays off the card");
        submit(&db, &design, &execution_id, "same", yes_no("rollout", "Use a flag?"));
        let groups = db
            .list_attention_groups(&design.product_id, Some(&project_id), None, Some("question"), None)
            .unwrap();
        let members = db.list_attentions_for_group(&groups[0].id).unwrap();
        assert_eq!(members.len(), 1, "same content_key must not append a second member");
        let question = card(&db, &design.id).expect("propose projects the JSON member");
        assert_eq!(question.text, "Use a flag?");
    }
}
