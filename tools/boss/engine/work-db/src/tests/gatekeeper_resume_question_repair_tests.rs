//! Re-brief and push-back on worker questions whose options are all plain resume.

use super::gatekeeper_routing_tests::{load_task, sample_question, start_chore_execution, submit_run_done_question};
use super::*;
use crate::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
use crate::test_support::{create_test_chore, create_test_product};
use boss_protocol::{
    AddDependencyInput, ChoiceDisposition, ExecutionStatus, FileCountBypassSpec, FrontendRequest, GatekeeperActionKind,
    GatekeeperDisposition, GatekeeperRefusal, GatekeeperResolution, OperatorAnswerType, OperatorChoiceOption,
    OperatorQuestion, OperatorQuestionStatus, ScopeDeferralStatus, TaskStatus, WorkItemPatch,
};

const BOUND_CARD_REFUSAL: &str = "A card with bound answers must retain its original decision.";

fn labelled_explanation(options: &[OperatorChoiceOption]) -> String {
    let mut text = String::from("Context:\nThe worker asked which approach to take.\n");
    for option in options {
        text.push_str(&option.label);
        text.push_str(":\nContinue with this approach.\n");
    }
    text.push_str("Recommendation:\nI recommend ");
    text.push_str(&options[0].label);
    text.push_str(" because it is safer.");
    text
}

fn question_with(answer_type: OperatorAnswerType) -> OperatorQuestion {
    let headings = match &answer_type {
        OperatorAnswerType::MultipleChoice { options, .. } => labelled_explanation(options),
        _ => sample_question("placeholder").explanation,
    };
    let text = match &answer_type {
        OperatorAnswerType::CreatePrerequisiteTask {
            file_count_bypass: Some(spec),
            ..
        } => OperatorAnswerType::no_coherent_split_question_text(spec),
        _ => "Which approach should the next run take?".to_owned(),
    };
    OperatorQuestion {
        text,
        explanation: headings,
        answer_type,
    }
}

fn all_resume_question() -> OperatorQuestion {
    question_with(OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption::resume("Coordinated maintenance window"),
        OperatorChoiceOption::resume("Shared locking in jj"),
    ]))
}

struct PendingCard {
    db: WorkDb,
    chore_id: String,
    execution_id: String,
    event_id: String,
    binding: GatekeeperBinding,
}

fn pending_card(name: &str, question: &OperatorQuestion) -> PendingCard {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("resume-repair")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch::builder()
            .description("Choose an approach and continue the work.")
            .build(),
    )
    .unwrap();
    let execution_id = start_chore_execution(&db, &chore.id);
    submit_run_done_question(&db, &execution_id, &chore.id, question, true, name);
    db.record_worker_awaiting_operator_answer(&execution_id, "Waiting for a decision", question)
        .unwrap()
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    PendingCard {
        chore_id: chore.id,
        execution_id,
        event_id: event.id.clone(),
        binding: GatekeeperBinding {
            event_id: event.id,
            spawn_token: "session".into(),
        },
        db,
    }
}

fn repair(card: &PendingCard, resolution: GatekeeperResolution) -> Result<boss_protocol::GatekeeperEventDetail> {
    card.db
        .resolve_gatekeeper_event(&card.binding, "Repair the brief and continue", resolution)
}

fn human_only_message(err: anyhow::Error) -> String {
    let message = err.to_string();
    assert_eq!(
        err.downcast_ref::<GatekeeperError>().map(|e| e.reason),
        Some(GatekeeperRefusal::HumanOnly),
        "{message}"
    );
    message
}

fn ready_continuations(db: &WorkDb, chore_id: &str, original_execution: &str) -> Vec<String> {
    db.list_executions(Some(chore_id))
        .unwrap()
        .into_iter()
        .filter(|execution| {
            execution.id != original_execution
                && matches!(
                    execution.status,
                    ExecutionStatus::Ready | ExecutionStatus::Queued | ExecutionStatus::WaitingDependency
                )
        })
        .map(|execution| execution.id)
        .collect()
}

#[test]
fn coordinator_rebrief_and_push_back_replace_an_all_resume_worker_question() {
    for resolution in [
        GatekeeperResolution::ReBrief {
            description: "Repair the import with a third approach that uses a lock file.".into(),
        },
        GatekeeperResolution::PushBack {
            feedback: "Neither option is right; continue with a lock file.".into(),
        },
    ] {
        let card = pending_card("All-resume repair", &all_resume_question());
        let rebrief = matches!(resolution, GatekeeperResolution::ReBrief { .. });
        repair(&card, resolution).unwrap();
        let event = card.db.get_gatekeeper_event(&card.event_id).unwrap().unwrap();
        assert_eq!(event.state, boss_protocol::GatekeeperEventState::Resolved);
        assert_eq!(
            event.disposition,
            Some(if rebrief {
                GatekeeperDisposition::ReBriefed
            } else {
                GatekeeperDisposition::PushedBack
            })
        );
        let questions = card.db.list_operator_questions(&card.chore_id).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
        assert_eq!(questions[0].withdrawn_reason.as_deref(), Some("gatekeeper_replaced"));
        let task = load_task(&card.db, &card.chore_id);
        assert_eq!(task.status, TaskStatus::Todo);
        assert!(task.blocked_reason.is_none());
        assert!(task.operator_question.is_none());
        if rebrief {
            assert_eq!(
                task.description,
                "Repair the import with a third approach that uses a lock file."
            );
        } else {
            assert!(
                task.description.contains("Coordinator feedback:"),
                "{}",
                task.description
            );
            assert!(
                task.description
                    .contains("Neither option is right; continue with a lock file."),
                "{}",
                task.description
            );
        }
        let next = ready_continuations(&card.db, &card.chore_id, &card.execution_id);
        assert_eq!(next.len(), 1, "repair must start one new run");
    }
}

#[test]
fn flag_off_refuses_rebrief_and_push_back_on_an_all_resume_card() {
    let card = pending_card("Flag-off all-resume", &all_resume_question());
    card.db.set_bg_coordinator_resume_question_repair(false).unwrap();
    for resolution in [
        GatekeeperResolution::ReBrief {
            description: "Repair the brief.".into(),
        },
        GatekeeperResolution::PushBack {
            feedback: "Try a third approach.".into(),
        },
    ] {
        let message = human_only_message(repair(&card, resolution).unwrap_err());
        assert!(message.contains(BOUND_CARD_REFUSAL), "{message}");
    }
    assert_eq!(
        card.db.list_operator_questions(&card.chore_id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );
}

fn bind_targets(db: &WorkDb, chore_id: &str, question: &mut OperatorQuestion) {
    if let OperatorAnswerType::MultipleChoice { options, .. } = &mut question.answer_type {
        for option in options.iter_mut().filter(|option| option.disposition.requires_target()) {
            option.target = Some(match option.disposition {
                ChoiceDisposition::RemoveDependency => {
                    let prerequisite = create_test_chore(db, load_task(db, chore_id).product_id, "Prerequisite");
                    crate::deps::insert_edge(&db.connect().unwrap(), chore_id, &prerequisite.id, "blocks", "1")
                        .unwrap();
                    prerequisite.id
                }
                ChoiceDisposition::ArchiveRevision => {
                    super::insert_revision_row(db, &load_task(db, chore_id).product_id, chore_id)
                }
                other => panic!("{} requires a target fixture", other.as_str()),
            });
        }
    }
    if let OperatorAnswerType::LinkPrerequisiteTask {
        existing_id,
        work_item_id,
        name,
        ..
    } = &mut question.answer_type
    {
        let existing = create_test_chore(db, load_task(db, chore_id).product_id, "Existing wait");
        *existing_id = Some(existing.id.clone());
        *work_item_id = existing.id;
        *name = "Existing wait".into();
    }
}

fn assert_rebrief_and_push_back_refused(label: &str, mut question: OperatorQuestion) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("resume-repair-refuse")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, label);
    db.update_work_item(
        &chore.id,
        WorkItemPatch::builder()
            .description("Choose an approach and continue the work.")
            .build(),
    )
    .unwrap();
    let execution_id = start_chore_execution(&db, &chore.id);
    bind_targets(&db, &chore.id, &mut question);
    submit_run_done_question(&db, &execution_id, &chore.id, &question, true, label);
    db.record_worker_awaiting_operator_answer(&execution_id, "Waiting for a decision", &question)
        .unwrap()
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "session".into(),
    };
    for resolution in [
        GatekeeperResolution::ReBrief {
            description: "Repair the brief.".into(),
        },
        GatekeeperResolution::PushBack {
            feedback: "Try a third approach.".into(),
        },
    ] {
        let err = db
            .resolve_gatekeeper_event(&binding, "Repair the brief and continue", resolution)
            .unwrap_err();
        let message = human_only_message(err);
        assert!(message.contains(BOUND_CARD_REFUSAL), "{label}: {message}");
    }
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper,
        "{label}"
    );
}

fn assert_all_resume_card_stays_pending(card: &PendingCard, err: anyhow::Error) {
    let message = human_only_message(err);
    assert!(message.contains(BOUND_CARD_REFUSAL), "{message}");
    assert_eq!(
        card.db.list_operator_questions(&card.chore_id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );
}

#[test]
fn cards_with_other_bound_options_keep_the_human_only_refusal() {
    for disposition in ChoiceDisposition::ALL {
        if disposition == ChoiceDisposition::Resume {
            continue;
        }
        let label = disposition.as_str();
        assert_rebrief_and_push_back_refused(
            label,
            question_with(OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Coordinated maintenance window"),
                OperatorChoiceOption::new(label, disposition),
            ])),
        );
    }

    for (label, answer_type) in [
        (
            "create_prerequisite",
            OperatorAnswerType::CreatePrerequisiteTask {
                name: "Extract shared helper".into(),
                brief: "Pull the shared helper into its own crate.".into(),
                file_count_bypass: None,
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            },
        ),
        (
            "file_count_bypass",
            OperatorAnswerType::CreatePrerequisiteTask {
                name: String::new(),
                brief: String::new(),
                file_count_bypass: Some(FileCountBypassSpec::new(48, 30)),
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            },
        ),
        (
            "link_prerequisite",
            OperatorAnswerType::LinkPrerequisiteTask {
                existing_id: None,
                existing_pr: None,
                work_item_id: String::new(),
                name: String::new(),
                pr_url: None,
            },
        ),
    ] {
        assert_rebrief_and_push_back_refused(label, question_with(answer_type));
    }

    assert_rebrief_and_push_back_refused(
        "scope_deferral",
        question_with(
            OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Coordinated maintenance window"),
                OperatorChoiceOption::resume("Shared locking in jj"),
            ])
            .with_scope_deferral(
                ScopeDeferralStatus::builder()
                    .confirm_effect("Confirm leaves this work untracked.")
                    .build(),
            ),
        ),
    );
}

#[test]
fn raise_card_refuses_to_replace_an_all_resume_worker_question() {
    let card = pending_card("Raise-card all-resume", &all_resume_question());
    let err = card
        .db
        .resolve_gatekeeper_event(
            &card.binding,
            "Ask a different question",
            GatekeeperResolution::RaiseCard {
                on_item: card.chore_id.clone(),
                question: Box::new(sample_question("Take a different approach?")),
                complete_item_on_yes: false,
                retry_ci_on_yes: None,
            },
        )
        .unwrap_err();
    assert_all_resume_card_stays_pending(&card, err);
}

#[test]
fn answer_without_answer_after_add_dependency_refuses_an_all_resume_card() {
    let card = pending_card("Link all-resume", &all_resume_question());
    let prerequisite = create_test_chore(&card.db, load_task(&card.db, &card.chore_id).product_id, "Prerequisite");
    card.db
        .apply_gatekeeper_mutation(
            &card.binding,
            FrontendRequest::AddDependency {
                input: AddDependencyInput {
                    dependent: card.chore_id.clone(),
                    prerequisite: prerequisite.id,
                    relation: Some("blocks".into()),
                },
            },
            |_| false,
        )
        .unwrap();
    let err = repair(&card, GatekeeperResolution::Answer { answer: None }).unwrap_err();
    assert_all_resume_card_stays_pending(&card, err);
}

#[test]
fn ci_retry_with_infra_rerun_off_refuses_an_all_resume_card() {
    let card = pending_card("CI-retry all-resume", &all_resume_question());
    card.db.set_bg_coordinator_infra_ci_rerun(false).unwrap();
    card.db
        .record_gatekeeper_action(
            &card.event_id,
            GatekeeperActionKind::RetryCiJob,
            &card.chore_id,
            &serde_json::json!({"status": "succeeded", "pr_url": "https://github.com/example/repo/pull/1", "job_key": "build"})
                .to_string(),
        )
        .unwrap();
    let err = repair(&card, GatekeeperResolution::Answer { answer: None }).unwrap_err();
    assert_all_resume_card_stays_pending(&card, err);
}
