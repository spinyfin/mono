use super::*;
use crate::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use boss_protocol::{
    GatekeeperRefusal, GatekeeperResolution, OperatorAnswer, OperatorQuestion, ProposalKind, ProposalState,
    RunDoneOutcome, RunDoneProposalPayload, WorkerFailureBasis,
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

fn decision_rewrite() -> (String, String) {
    (
        LEGACY_HEADLINE.into(),
        "Context:\nThe follow-up stopped because adding that column needs your decision.\nSend answer:\nSay whether to add the column, the migration, and withdrawal; it is added to the brief and the work runs again.\nPark:\nLeave the follow-up parked without adding the column.\nRecommendation:\nI recommend Park because a stale doc link is rare and the new column has to be maintained.".into(),
    )
}

const LEGACY_HEADLINE: &str = "Store where each doc link came from (new column and migration, about 10-15 files) so that a link added for a doc-only PR is withdrawn when code is added?";

/// A rewrite of the three-button card raised with the single-card switch off.
fn legacy_rewrite() -> (String, String) {
    (
        LEGACY_HEADLINE.into(),
        "Context:\nThe follow-up stopped because adding that column needs your decision.\nRe-run as is:\nStart another run with the current brief, which does not add the column.\nEdit brief and re-run:\nAdd the column, the migration, and withdrawal when a later revision has code, then run again.\nPark:\nLeave the follow-up parked without adding the column.\nRecommendation:\nI recommend Edit brief and re-run because the column is how a doc-only link is withdrawn when code is added.".into(),
    )
}

fn single_card_off(db: &WorkDb) {
    db.set_metadata(crate::stop_card_pairing::FLAG_KEY, "false").unwrap();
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
        single_card_off(&db);
        let product = create_test_product(&db);
        let original = work(&db, product.id, "Clarify import requirements");
        let exec = create_ready_chore_execution(&db, original.id.clone());
        let summary = "Need a scope decision\n  Keep this indentation and punctuation: `value`.\n";
        fail(&db, &original, &exec.id, summary);
        let (text, explanation) = legacy_rewrite();
        resolve(
            &db,
            &original.id,
            GatekeeperResolution::Forward {
                retry_ci_on_yes: None,
                text: text.clone(),
                explanation: explanation.clone(),
            },
        );
        let question = task(&db, &original.id).operator_question.unwrap();
        assert_eq!(question.text, text);
        assert_eq!(question.explanation, explanation);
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
        let stored_before: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = ?1",
                [&question.id],
                |row| row.get(0),
            )
            .unwrap();
        let stored_question: OperatorQuestion = serde_json::from_str(&stored_before).unwrap();
        assert_eq!(stored_question.text, text);
        assert_eq!(stored_question.explanation, explanation);
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: if edit { "Edit brief and re-run" } else { "Re-run as is" }.into(),
            },
        )
        .unwrap();
        let stored_after: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = ?1",
                [&question.id],
                |row| row.get(0),
            )
            .unwrap();
        let stored_after_question: OperatorQuestion = serde_json::from_str(&stored_after).unwrap();
        assert_eq!(stored_after_question.text, stored_question.text);
        assert_eq!(stored_after_question.explanation, stored_question.explanation);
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
    single_card_off(&db);
    let product = create_test_product(&db);
    let original = work(&db, product.id, "Cancel the brief edit");
    let exec = create_ready_chore_execution(&db, original.id.clone());
    fail(&db, &original, &exec.id, "The requirement is unclear");
    let (text, explanation) = legacy_rewrite();
    resolve(
        &db,
        &original.id,
        GatekeeperResolution::Forward {
            retry_ci_on_yes: None,
            text,
            explanation,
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
            let (text, explanation) = decision_rewrite();
            repair(
                &db,
                &binding,
                GatekeeperResolution::Forward {
                    retry_ci_on_yes: None,
                    text,
                    explanation,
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
    let (text, explanation) = decision_rewrite();
    repair(
        &db,
        &binding,
        GatekeeperResolution::Forward {
            retry_ci_on_yes: None,
            text: text.clone(),
            explanation: explanation.clone(),
        },
    );
    let question = task(&db, &original.id).operator_question.unwrap();
    assert_eq!(question.text, text);
    assert_eq!(question.explanation, explanation);
    let explanation = question.provenance.unwrap().original_question.unwrap().explanation;
    let detail = task(&db, &original.id).blocked_detail.unwrap();
    for text in [explanation, detail] {
        assert_eq!(text.matches("CI runner lost its disk").count(), 1, "{text}");
        assert!(text.contains("worker declared it could not complete"), "{text}");
    }
}

fn outcome() -> boss_protocol::GatekeeperOutcome {
    boss_protocol::GatekeeperOutcome {
        situation: "Worker could not finish".into(),
        decision: "Review next step".into(),
        reason: "Verified the current brief and environment".into(),
        actions: vec!["Applied the selected action".into()],
    }
}

fn labelled_stop_explanation() -> String {
    "Context:\nThe follow-up stopped because it could not complete the work.\nRe-run as is:\nStart another run with the current brief.\nEdit brief and re-run:\nOpen the brief editor, then run again.\nPark:\nLeave the follow-up parked.\nRecommendation:\nI recommend Edit brief and re-run because the current brief is missing the needed column.".into()
}

fn generic_recommendation_explanation() -> String {
    "Context:\nThe follow-up stopped because it could not complete the work.\nRe-run as is:\nStart another run with the current brief.\nEdit brief and re-run:\nOpen the brief editor, then run again.\nPark:\nLeave the follow-up parked.\nRecommendation:\nReview the worker's explanation before choosing whether the brief needs to change.".into()
}

fn forward_resolution(text: impl Into<String>, explanation: impl Into<String>) -> GatekeeperResolution {
    GatekeeperResolution::Forward {
        retry_ci_on_yes: None,
        text: text.into(),
        explanation: explanation.into(),
    }
}

fn forward_err(db: &WorkDb, binding: &GatekeeperBinding, text: &str, explanation: &str) -> anyhow::Error {
    db.resolve_structured_gatekeeper_event(binding, &outcome(), forward_resolution(text, explanation))
        .unwrap_err()
}

fn assert_invalid_resolution(err: anyhow::Error, needle: &str) {
    let gatekeeper = err.downcast_ref::<GatekeeperError>().expect("gatekeeper refusal");
    assert_eq!(gatekeeper.reason, GatekeeperRefusal::InvalidResolution);
    assert!(
        gatekeeper.message.contains(needle),
        "expected {needle:?} in {}",
        gatekeeper.message
    );
}

fn insert_open_question(db: &WorkDb, item: &str, id: &str, text: &str) {
    let question = OperatorQuestion {
        text: text.into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nThe follow-up already asked this.\nYes:\nAdd the column, the migration, and withdrawal.\nNo:\nPark the follow-up.\nRecommendation:\nI recommend Yes because a doc-only link must be withdrawn when code is added.".into(),
    };
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES (?1, ?2, NULL, NULL, ?3, 'open', '1')",
            params![id, item, serde_json::to_string(&question).unwrap()],
        )
        .unwrap();
}

#[test]
fn generic_stop_headlines_are_detected() {
    assert!(is_generic_stop_headline(GENERIC_STOP_HEADLINE));
    assert!(is_generic_stop_headline(
        "The doc-link follow-up stopped until you decide about storing where links came from. What next?"
    ));
    assert!(is_generic_stop_headline(
        "The worker could not finish. What should happen next?"
    ));
    assert!(!is_generic_stop_headline(
        "Store where each doc link came from (new column and migration, about 10-15 files) so that a link added for a doc-only PR is withdrawn when code is added?"
    ));
}

#[test]
fn forwarding_the_generic_stop_card_is_refused() {
    for (text, explanation) in [
        (
            "The doc-link follow-up stopped until you decide about storing where links came from. What next?",
            labelled_stop_explanation(),
        ),
        (
            "Store where each doc link came from so a doc-only link is withdrawn when code is added?",
            generic_recommendation_explanation(),
        ),
    ] {
        let (_dir, db) = open_db();
        let (original, binding) = blocked_under_review(&db, "Doc-link follow-up");
        assert_invalid_resolution(
            forward_err(&db, &binding, text, &explanation),
            "Do not forward the generic worker-stop card",
        );
        assert_eq!(
            task(&db, &original.id).blocked_reason.as_deref(),
            Some("awaiting_gatekeeper")
        );
        assert!(task(&db, &original.id).operator_question.is_none());
    }
}

#[test]
fn forwarding_the_generic_stop_card_is_restored_when_the_flag_is_off() {
    let (_dir, db) = open_db();
    single_card_off(&db);
    db.set_forwarded_card_decision(false).unwrap();
    let (original, binding) = blocked_under_review(&db, "Doc-link follow-up");
    db.resolve_structured_gatekeeper_event(
        &binding,
        &outcome(),
        forward_resolution(legacy_rewrite().0, legacy_rewrite().1),
    )
    .unwrap();
    let question = task(&db, &original.id).operator_question.unwrap();
    assert_eq!(question.text, GENERIC_STOP_HEADLINE);
    assert_eq!(
        question.answer_type.choice_disposition("Park"),
        Some(boss_protocol::ChoiceDisposition::Park)
    );
    assert_eq!(
        question.answer_type.choice_disposition("Re-run as is"),
        Some(boss_protocol::ChoiceDisposition::Restart)
    );
    assert_eq!(
        question.answer_type.choice_disposition("Edit brief and re-run"),
        Some(boss_protocol::ChoiceDisposition::Resume)
    );
    let stored: OperatorQuestion = serde_json::from_str(
        &db.connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open'",
                [&original.id],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stored.text, GENERIC_STOP_HEADLINE);
    assert_eq!(question.text, stored.text);
    assert_eq!(question.explanation, stored.explanation);
    assert_eq!(
        question.provenance.unwrap().origin,
        boss_protocol::OperatorQuestionProvenanceOrigin::Rewritten
    );
}

#[test]
fn forwarding_beside_an_open_question_is_refused() {
    let (_dir, db) = open_db();
    let (original, binding) = blocked_under_review(&db, "Doc-link follow-up");
    let specific = "Store where each doc link came from so a doc-only link is withdrawn when code is added?";
    insert_open_question(&db, &original.id, "oq_specific_doc_link", specific);
    let (text, explanation) = decision_rewrite();
    assert_invalid_resolution(
        forward_err(&db, &binding, &text, &explanation),
        "already has a more specific open question",
    );
    assert_eq!(
        task(&db, &original.id).blocked_reason.as_deref(),
        Some("awaiting_gatekeeper")
    );
    assert_eq!(task(&db, &original.id).operator_question.unwrap().text, specific);
}

#[test]
fn answering_without_a_choice_leaves_the_existing_open_question() {
    let (_dir, db) = open_db();
    let (original, binding) = blocked_under_review(&db, "Doc-link follow-up");
    let specific = "Store where each doc link came from so a doc-only link is withdrawn when code is added?";
    insert_open_question(&db, &original.id, "oq_specific_doc_link", specific);
    db.resolve_structured_gatekeeper_event(&binding, &outcome(), GatekeeperResolution::Answer { answer: None })
        .unwrap();
    let after = task(&db, &original.id);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(after.blocked_detail.is_none());
    let remaining = after.operator_question.as_ref().unwrap();
    assert_eq!(remaining.id, "oq_specific_doc_link");
    assert_eq!(remaining.text, specific);
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_none());
}

#[test]
fn independent_cards_do_not_replace_or_block_the_worker_stop_decision() {
    for kind in ["candidate_review", "origin_gap"] {
        let (_dir, db) = open_db();
        let (original, binding) = blocked_under_review(&db, "Doc-link follow-up");
        insert_open_question(&db, &original.id, "oq_independent", "Review the independent proposal?");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET question_kind = ?1 WHERE id = 'oq_independent'",
                [kind],
            )
            .unwrap();
        let pending_id = db
            .get_active_gatekeeper_event_for_item(&original.id)
            .unwrap()
            .unwrap()
            .operator_question_id
            .unwrap();
        let err = db
            .resolve_structured_gatekeeper_event(&binding, &outcome(), GatekeeperResolution::Answer { answer: None })
            .unwrap_err();
        assert_invalid_resolution(err, "An answer is required");
        assert_eq!(
            task(&db, &original.id).blocked_reason.as_deref(),
            Some("awaiting_gatekeeper")
        );
        assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_some());
        let (text, explanation) = decision_rewrite();
        db.resolve_structured_gatekeeper_event(&binding, &outcome(), forward_resolution(&text, &explanation))
            .unwrap();
        let conn = db.connect().unwrap();
        let (status, stored_text): (String, String) = conn
            .query_row(
                "SELECT status, json_extract(question_json, '$.text') FROM operator_questions WHERE id = ?1",
                [pending_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "open");
        assert_eq!(stored_text, text);
        let independent_status: String = conn
            .query_row(
                "SELECT status FROM operator_questions WHERE id = 'oq_independent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(independent_status, "open");
    }
}
