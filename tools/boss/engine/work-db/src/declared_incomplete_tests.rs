use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use boss_protocol::{
    GatekeeperResolution, OperatorAnswer, ProposalKind, ProposalState, RunDoneOutcome, RunDoneProposalPayload,
    WorkerFailureBasis,
};

fn declare(db: &WorkDb, task: &Task, execution: &str, summary: &str) {
    declare_with(db, task, execution, summary, None);
}

fn declare_with(db: &WorkDb, task: &Task, execution: &str, summary: &str, question: Option<OperatorQuestion>) {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: summary.into(),
        question,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    let result = db
        .submit_worker_proposal_with_apply_flags(
            crate::SubmitWorkerProposalInput {
                execution_id: execution,
                work_item_id: &task.id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: execution,
            },
            crate::ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(result.proposal.state, ProposalState::Applied);
}

fn fail(db: &WorkDb, task: &Task, execution: &str, summary: &str) {
    db.start_execution_run(execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    declare(db, task, execution, summary);
    db.record_worker_failure_with_gatekeeper(
        execution,
        "worker declared it could not complete",
        WorkerFailureBasis::DeclaredBlocked,
        true,
    )
    .unwrap()
    .unwrap();
}

fn task(db: &WorkDb, id: &str) -> Task {
    query_task(&db.connect().unwrap(), id).unwrap().unwrap()
}

fn work(db: &WorkDb, product_id: String, name: &str) -> Task {
    let item = create_test_chore(db, product_id, name);
    db.update_work_item(
        &item.id,
        WorkItemPatch::builder()
            .description("Repair CSV import using the existing parser.")
            .build(),
    )
    .unwrap();
    task(db, &item.id)
}

fn queued(db: &WorkDb, id: &str) -> Vec<String> {
    db.connect().unwrap().prepare("SELECT id FROM work_executions WHERE work_item_id = ?1 AND status IN ('ready', 'queued', 'waiting_dependency')")
        .unwrap().query_map([id], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

fn reconcile_dependency(db: &WorkDb, id: &str) {
    crate::dispatch_helpers::reconcile_work_item_execution(
        &db.connect().unwrap(),
        &mut boss_protocol::ExecutionReconcileResult::default(),
        id,
        boss_protocol::ExecutionKind::ChoreImplementation,
        boss_protocol::ExecutionStatus::Ready,
    )
    .unwrap();
}

fn resolve(db: &WorkDb, id: &str, resolution: GatekeeperResolution) -> boss_protocol::GatekeeperEventDetail {
    let event = db.get_active_gatekeeper_event_for_item(id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.resolve_structured_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event.id,
            spawn_token: "session".into(),
        },
        &boss_protocol::GatekeeperOutcome {
            situation: "Worker could not finish".into(),
            decision: "Review next step".into(),
            reason: "Verified the current brief and environment".into(),
            actions: vec!["Applied the selected action".into()],
        },
        resolution,
    )
    .unwrap()
}

#[test]
fn coordinator_rerun_records_outcome_and_repeated_unchanged_brief_escalates() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Repair import");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(
        &db,
        &original,
        &exec.id,
        "Credentials unavailable\nThe staging token has expired.\n",
    );
    assert!(
        task(&db, &original.id).operator_question.is_none(),
        "coordinator reviews first"
    );
    assert_eq!(
        task(&db, &original.id).blocked_reason.as_deref(),
        Some("awaiting_gatekeeper")
    );
    assert!(db.is_conflict_revision_running_or_queued(&original.id).unwrap());
    reconcile_dependency(&db, &original.id);
    assert!(
        queued(&db, &original.id).is_empty(),
        "coordinator review must hold dispatch"
    );
    let detail = resolve(&db, &original.id, GatekeeperResolution::Rerun);
    assert!(
        detail
            .actions
            .iter()
            .any(|a| a.action_kind == boss_protocol::GatekeeperActionKind::RestartWorker)
    );
    assert_eq!(
        task(&db, &original.id).description,
        original.description,
        "rerun preserves the brief exactly"
    );
    let next = queued(&db, &original.id);
    assert_eq!(next.len(), 1);
    fail(
        &db,
        &task(&db, &original.id),
        &next[0],
        "Still unavailable\nA human must supply the credential.",
    );
    let after = task(&db, &original.id);
    let question = after.operator_question.unwrap();
    assert!(
        question
            .explanation
            .ends_with("Still unavailable\nA human must supply the credential.")
    );
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_none());
    assert!(queued(&db, &original.id).is_empty());
    let digest = db.gatekeeper_digest_filtered(None, Some(&original.id), 10).unwrap();
    assert!(digest.events.iter().any(|e| {
        e.actions
            .iter()
            .any(|a| a.detail_json.contains("\"outcome\":\"rerun\""))
    }));
}

#[test]
fn forwarding_preserves_explanation_owner_can_rerun_or_edit_then_save() {
    for edit in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let original = work(&db, product.id, "Clarify import requirements");
        let exec = create_ready_chore_execution(&db, original.id.clone());
        let summary = "Need a scope decision\n  Keep this indentation and punctuation: `value`.\n";
        fail(&db, &original, &exec.id, summary);
        resolve(
            &db,
            &original.id,
            GatekeeperResolution::Forward {
                retry_ci_on_yes: None,
                text: "Rewritten".into(),
                explanation: "Must not replace evidence".into(),
            },
        );
        let question = task(&db, &original.id).operator_question.unwrap();
        assert_eq!(question.text, "Rewritten");
        assert_eq!(question.explanation, "Must not replace evidence");
        assert!(question.run_summary.is_none());
        let provenance = question.provenance.as_ref().unwrap();
        assert!(provenance.forwarded_rewrite);
        assert_eq!(
            provenance.decision_summary.as_deref(),
            Some(
                "Review next step — Verified the current brief and environment\nSituation: Worker could not finish\nActions:\n- Applied the selected action"
            )
        );
        let raw = provenance.original_question.as_ref().unwrap();
        assert!(raw.explanation.ends_with(summary));
        assert_eq!(raw.run_summary.as_deref(), Some(summary));
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: if edit { "Edit brief and re-run" } else { "Re-run as is" }.into(),
            },
        )
        .unwrap();
        if edit {
            assert!(task(&db, &original.id).blocked_detail.unwrap().contains(summary));
            assert!(queued(&db, &original.id).is_empty());
            assert_eq!(task(&db, &original.id).blocked_reason.as_deref(), Some(EDITING_BRIEF));
            assert!(db.is_conflict_revision_running_or_queued(&original.id).unwrap());
            assert_eq!(
                crate::status_reason::blocked_state(Some(EDITING_BRIEF)),
                ("awaiting your brief edit".into(), boss_protocol::NEXT_ACTOR_HUMAN)
            );
            reconcile_dependency(&db, &original.id);
            assert!(
                queued(&db, &original.id).is_empty(),
                "dependency reconciliation must honor the edit hold"
            );
            assert_eq!(
                task(&db, &original.id).blocked_detail.as_deref(),
                Some(format!("Worker could not finish:\n{summary}").as_str())
            );
            db.update_work_item(
                &original.id,
                WorkItemPatch::builder()
                    .description("Use the existing CSV parser and retain invalid rows for correction.")
                    .build(),
            )
            .unwrap();
        } else {
            assert_eq!(task(&db, &original.id).description, original.description);
        }
        assert_eq!(queued(&db, &original.id).len(), 1);
    }
}

#[test]
fn coordinator_park_never_queues_work() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Wait for vendor");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(&db, &original, &exec.id, "Vendor capability is unavailable");
    resolve(&db, &original.id, GatekeeperResolution::Park);
    assert!(db.is_parked(&original.id).unwrap());
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn rerun_preserves_a_title_only_items_empty_brief() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = create_test_chore(&db, product.id, "Repair import");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(&db, &original, &exec.id, "The import fixture is unavailable");
    resolve(&db, &original.id, GatekeeperResolution::Rerun);
    assert_eq!(task(&db, &original.id).description, "");
    assert_eq!(queued(&db, &original.id).len(), 1);
}

#[test]
fn stranded_autostart_recovery_is_idempotent_and_flagged() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Recover silent failure");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    declare(
        &db,
        &original,
        &exec.id,
        "Missing test fixture\nThe provided endpoint does not exist.",
    );
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&exec.id])
        .unwrap();
    db.set_metadata(DECLARED_INCOMPLETE_DECISIONS_FLAG, "false").unwrap();
    assert_eq!(db.reconcile_declared_incomplete_decisions(true).unwrap(), 0);
    db.set_metadata(DECLARED_INCOMPLETE_DECISIONS_FLAG, "true").unwrap();
    assert_eq!(db.reconcile_declared_incomplete_decisions(true).unwrap(), 1);
    assert_eq!(db.reconcile_declared_incomplete_decisions(true).unwrap(), 0);
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_some());
}

#[test]
fn changed_brief_allows_review_again_and_flag_off_refuses_coordinator_rerun() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Repair import requirements");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(&db, &original, &exec.id, "The parser requirement is unclear");
    resolve(&db, &original.id, GatekeeperResolution::Rerun);
    let next = queued(&db, &original.id).pop().unwrap();
    db.update_work_item(
        &original.id,
        WorkItemPatch::builder()
            .description("Use CSV, retaining invalid rows for correction.")
            .build(),
    )
    .unwrap();
    fail(&db, &task(&db, &original.id), &next, "The input fixture is missing");
    let event = db.get_active_gatekeeper_event_for_item(&original.id).unwrap().unwrap();
    assert!(task(&db, &original.id).operator_question.is_none());
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.set_metadata(DECLARED_INCOMPLETE_DECISIONS_FLAG, "false").unwrap();
    let err = db
        .resolve_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event.id,
                spawn_token: "session".into(),
            },
            "Try again",
            GatekeeperResolution::Rerun,
        )
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn repeated_blocker_with_a_structured_question_goes_straight_to_the_owner() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Repair import fixture");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(&db, &original, &exec.id, "The staging token has expired");
    resolve(&db, &original.id, GatekeeperResolution::Rerun);
    let next = queued(&db, &original.id).pop().unwrap();
    db.start_execution_run(&next, "worker", "session-2", "lease-2", "workspace", "/tmp/workspace")
        .unwrap();
    let question = OperatorQuestion {
        text: "Should the import test use a local fixture?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nThe staging token has expired.\nYes:\nThe next run uses a local fixture.\nNo:\nThe next run waits for a new token.\nRecommendation:\nI recommend Yes because it is quick.".into(),
    };
    declare_with(
        &db,
        &task(&db, &original.id),
        &next,
        "The token is still expired",
        Some(question.clone()),
    );
    db.record_worker_awaiting_operator_answer(&next, "blocked again", &question)
        .unwrap();
    let after = task(&db, &original.id);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(after.operator_question.is_some());
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_none());
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn recovery_leaves_human_driven_rows_alone() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Taken over by a person");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    declare(&db, &original, &exec.id, "Missing test fixture");
    let conn = db.connect().unwrap();
    conn.execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&exec.id])
        .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active', human_driven = 1, autostart = 0 WHERE id = ?1",
        [&original.id],
    )
    .unwrap();
    drop(conn);
    assert_eq!(db.reconcile_declared_incomplete_decisions(true).unwrap(), 0);
    assert_eq!(task(&db, &original.id).status, TaskStatus::Active);
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_none());
}

#[test]
fn saving_the_brief_unchanged_reopens_the_decision() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Cancel the brief edit");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(&db, &original, &exec.id, "The requirement is unclear");
    resolve(
        &db,
        &original.id,
        GatekeeperResolution::Forward {
            retry_ci_on_yes: None,
            text: "Needs the owner".into(),
            explanation: "Scope decision".into(),
        },
    );
    let question = task(&db, &original.id).operator_question.unwrap();
    let edit = OperatorAnswer::MultipleChoice {
        value: "Edit brief and re-run".into(),
    };
    db.answer_operator_question(&question.id, edit.clone()).unwrap();
    let held = task(&db, &original.id);
    assert!(!crate::exec_status_helpers::task_accepts_execution(&held));
    db.update_work_item(
        &original.id,
        WorkItemPatch::builder().description(held.description.clone()).build(),
    )
    .unwrap();
    let reopened = task(&db, &original.id);
    assert_eq!(reopened.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(reopened.operator_question.unwrap().id, question.id);
    assert!(queued(&db, &original.id).is_empty());
    db.answer_operator_question(&question.id, edit).unwrap();
    assert_eq!(task(&db, &original.id).blocked_reason.as_deref(), Some(EDITING_BRIEF));
}

const BLOCKER: &str = "CI runner lost its disk\n\nThe build never started.\n";

/// A coordinator-reviewed declared-incomplete row, with its event claimed.
fn blocked_under_review(db: &WorkDb, name: &str) -> (Task, GatekeeperBinding) {
    let product = create_test_product(db);
    let original = work(db, product.id, name);
    let exec = create_ready_chore_execution(db, original.id.clone());
    fail(db, &original, &exec.id, BLOCKER);
    let event = db.get_active_gatekeeper_event_for_item(&original.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id,
        spawn_token: "session".into(),
    };
    (task(db, &original.id), binding)
}

fn repair(db: &WorkDb, binding: &GatekeeperBinding, resolution: GatekeeperResolution) {
    db.resolve_gatekeeper_event(binding, "Repaired the blocker", resolution)
        .unwrap();
}

fn assert_no_card(db: &WorkDb, id: &str) {
    assert!(task(db, id).operator_question.is_none());
    assert!(db.get_active_gatekeeper_event_for_item(id).unwrap().is_none());
}

#[test]
fn coordinator_resolves_a_declared_blocker_after_a_ci_retry() {
    let (_dir, db) = open_db();
    let (original, binding) = blocked_under_review(&db, "Repair import CI");
    let pr_url = "https://github.com/example/repo/pull/42";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            params![original.id, pr_url],
        )
        .unwrap();
    db.record_gatekeeper_action(
        &binding.event_id,
        boss_protocol::GatekeeperActionKind::RetryCiJob,
        &original.id,
        &serde_json::json!({"status": "succeeded", "pr_url": pr_url, "job_key": "build"}).to_string(),
    )
    .unwrap();
    repair(&db, &binding, GatekeeperResolution::Answer { answer: None });
    assert_eq!(task(&db, &original.id).status, TaskStatus::InReview);
    assert_no_card(&db, &original.id);
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn coordinator_links_a_prerequisite_for_a_declared_blocker() {
    let (_dir, db) = open_db();
    let (original, binding) = blocked_under_review(&db, "Import after fixture");
    let prerequisite = work(&db, original.product_id.clone(), "Add the import fixture");
    db.apply_gatekeeper_mutation(
        &binding,
        boss_protocol::FrontendRequest::AddDependency {
            input: boss_protocol::AddDependencyInput {
                dependent: original.id.clone(),
                prerequisite: prerequisite.id.clone(),
                relation: None,
            },
        },
        |_| false,
    )
    .unwrap();
    repair(&db, &binding, GatekeeperResolution::Answer { answer: None });
    assert_eq!(task(&db, &original.id).blocked_reason.as_deref(), Some("dependency"));
    assert_no_card(&db, &original.id);
}

#[test]
fn coordinator_push_back_and_re_brief_replace_a_declared_incomplete_card() {
    for description in [
        GatekeeperResolution::PushBack {
            feedback: "Build locally before declaring the runner unusable.".into(),
        },
        GatekeeperResolution::ReBrief {
            description: "Repair the import without the lost runner.".into(),
        },
    ] {
        let (_dir, db) = open_db();
        let (original, binding) = blocked_under_review(&db, "Repair import");
        repair(&db, &binding, description);
        assert_eq!(task(&db, &original.id).status, TaskStatus::Todo);
        assert_no_card(&db, &original.id);
        assert_eq!(queued(&db, &original.id).len(), 1);
    }
}

#[test]
fn coordinator_raises_a_different_card_for_a_declared_blocker() {
    let (_dir, db) = open_db();
    let (original, binding) = blocked_under_review(&db, "Repair import runner");
    repair(
        &db,
        &binding,
        GatekeeperResolution::RaiseCard {
            retry_ci_on_yes: None,
            on_item: original.id.clone(),
            question: Box::new(OperatorQuestion {
                text: "Should the import build on the local machine?".into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation: "Context:\nThe build runner lost its disk.\nYes:\nThe next run builds locally.\nNo:\nThe next run waits for the runner.\nRecommendation:\nI recommend Yes because it is quick.".into(),
            }),
            complete_item_on_yes: false,
        },
    );
    let question = task(&db, &original.id).operator_question.unwrap();
    assert_eq!(question.text, "Should the import build on the local machine?");
}

#[test]
fn forward_and_unavailability_keep_the_explanation_on_the_row() {
    for forward in [true, false] {
        let (_dir, db) = open_db();
        let (original, binding) = blocked_under_review(&db, "Repair import");
        let detail = original.blocked_detail.clone().unwrap();
        if forward {
            repair(
                &db,
                &binding,
                GatekeeperResolution::Forward {
                    retry_ci_on_yes: None,
                    text: "Needs the owner".into(),
                    explanation: "Scope decision".into(),
                },
            );
        } else {
            db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        }
        let after = task(&db, &original.id);
        assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert_eq!(after.blocked_detail, Some(detail));
    }
}

#[test]
fn forwarded_card_keeps_worker_explanation_once_in_raw_details() {
    let (_dir, db) = open_db();
    let (original, binding) = blocked_under_review(&db, "Repair import");
    repair(
        &db,
        &binding,
        GatekeeperResolution::Forward {
            retry_ci_on_yes: None,
            text: "Needs the owner".into(),
            explanation: "Scope decision".into(),
        },
    );
    let question = task(&db, &original.id).operator_question.unwrap();
    assert_eq!(question.text, "Needs the owner");
    assert_eq!(question.explanation, "Scope decision");
    let explanation = question.provenance.unwrap().original_question.unwrap().explanation;
    let detail = task(&db, &original.id).blocked_detail.unwrap();
    for text in [explanation, detail] {
        assert_eq!(text.matches("CI runner lost its disk").count(), 1, "{text}");
        assert!(text.contains("worker declared it could not complete"), "{text}");
    }
}
