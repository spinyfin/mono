//! Prerequisite completion invalidates the decision's premise, not just its edge.
use super::*;
use boss_protocol::{GatekeeperDisposition, GatekeeperEventState, OperatorAnswer, OperatorQuestionStatus};

fn file_waiting_question(fx: &Fx, reason: &str, criterion: &str) -> (String, String, String) {
    let prerequisite = fx.pr_item("Repair green tests", "pass");
    let dependent = fx.chore("Rebase and test the dependent change");
    fx.sql(&format!(
        "UPDATE tasks SET status = 'blocked', blocked_reason = '{reason}',
         blocked_detail = 'Original hold', autostart = 1, last_status_actor = 'engine'
         WHERE id = '{dependent}';
         INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
         VALUES ('{dependent}', '{prerequisite}', '1')"
    ));
    let run = file_merge_question(fx, &dependent, &prerequisite, criterion);
    (dependent, prerequisite, run)
}

fn file_merge_question(fx: &Fx, dependent: &str, prerequisite: &str, criterion: &str) -> String {
    let run = fx.run(dependent, FINGERPRINT, "S13_revision_chain");
    let result = done(
        fx,
        &run,
        json!({
            "outcome": "blocked", "summary": "The prerequisite must land first", "criterion": criterion,
            "question": {
                "text": "Merge the test fix and continue?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nTests need a prerequisite fix.\nYes:\nMerge the fix and rebase and test the dependent change.\nNo:\nKeep waiting.\nRecommendation:\nI recommend Yes because the prerequisite is ready."
            },
            "answer_actions": [{"answer": "yes", "action": {"kind": "merge", "item": prerequisite}}]
        }),
        "ask",
    );
    assert_eq!(
        result.proposal.state,
        ProposalState::Applied,
        "{:?}",
        result.proposal.decision_reason
    );
    run
}

fn waiting_question(fx: &Fx, reason: &str, criterion: &str) -> (String, String) {
    let (dependent, prerequisite, run) = file_waiting_question(fx, reason, criterion);
    fx.db.finish_progression_declared(&run).unwrap();
    assert_eq!(
        fx.task(&dependent).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    (dependent, prerequisite)
}

#[test]
fn merge_between_question_filing_and_run_finalization_cannot_leave_a_stale_hold() {
    let fx = fx();
    let (dependent, prerequisite, run) = file_waiting_question(&fx, "dependency", "2");
    merge(&fx, &prerequisite);
    fx.db.finish_progression_declared(&run).unwrap();
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
    assert!(
        fx.db
            .list_operator_questions(&dependent)
            .unwrap()
            .iter()
            .all(|q| q.status != OperatorQuestionStatus::Open)
    );
    assert!(
        fx.db
            .list_executions(Some(&dependent))
            .unwrap()
            .iter()
            .any(|e| e.kind == ExecutionKind::ChoreImplementation && e.status == ExecutionStatus::Ready)
    );
}

fn merge(fx: &Fx, prerequisite: &str) {
    fx.db
        .mark_chore_pr_merged(prerequisite, &fx.task(prerequisite).pr_url.unwrap())
        .unwrap()
        .unwrap();
}

#[test]
fn prerequisite_merge_withdraws_obsolete_action_card_and_releases_dependent() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    merge(&fx, &prerequisite);
    let question = fx.db.list_operator_questions(&dependent).unwrap().remove(0);
    assert_eq!(question.status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(question.withdrawn_reason.as_deref(), Some("prerequisite_completed"));
    assert!(
        question.answer.is_none(),
        "completion must not fabricate owner approval"
    );
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Todo);
    assert!(task.autostart);
    assert!(task.blocked_reason.is_none());
    assert!(
        fx.db
            .list_executions(Some(&dependent))
            .unwrap()
            .iter()
            .any(|e| e.kind == ExecutionKind::ChoreImplementation && e.status == ExecutionStatus::Ready)
    );
}

#[test]
fn merge_answer_after_completion_records_satisfaction_and_continues() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    // A legacy completion missed the cascade; the answer must still work.
    fx.sql(&format!("UPDATE tasks SET status = 'done' WHERE id = '{prerequisite}'"));
    fx.db
        .answer_operator_question_with(&dependent, OperatorAnswer::YesNo { value: true }, &fx.checker)
        .unwrap();
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap().remove(0).status,
        OperatorQuestionStatus::Answered
    );
    assert!(fx.task(&dependent).description.contains("nothing was left to change"));
    assert!(fx.task(&dependent).description.contains("is already done"));
    assert!(
        !fx.task(&dependent)
            .description
            .contains("pull request is already completed")
    );
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
    assert!(
        fx.db
            .list_executions(Some(&dependent))
            .unwrap()
            .iter()
            .any(|e| e.kind == ExecutionKind::ChoreImplementation && e.status == ExecutionStatus::Ready)
    );
}

#[test]
fn completion_restores_a_separate_hold_instead_of_erasing_it() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "ci_failure", "2");
    merge(&fx, &prerequisite);
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap().remove(0).status,
        OperatorQuestionStatus::Withdrawn
    );
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure"));
    assert_eq!(task.blocked_detail.as_deref(), Some("Original hold"));
}

#[test]
fn prerequisite_completion_does_not_answer_a_policy_decision() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "3");
    merge(&fx, &prerequisite);
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap().remove(0).status,
        OperatorQuestionStatus::Open
    );
    assert_eq!(
        fx.task(&dependent).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

#[test]
fn sweep_recovers_action_card_left_open_before_prerequisite_completion_was_observed() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    fx.sql(&format!("UPDATE tasks SET status = 'done' WHERE id = '{prerequisite}'"));
    assert!(
        fx.db
            .list_dependency_blocked_candidates()
            .unwrap()
            .iter()
            .any(|(id, _)| id == &dependent)
    );
    assert!(fx.db.try_unblock_dependency_if_resolved(&dependent).unwrap());
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
    assert!(!fx.db.try_unblock_dependency_if_resolved(&dependent).unwrap());
}

#[test]
fn older_card_without_full_snapshot_recovers_from_its_audit() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    fx.sql("DELETE FROM progression_question_prior_state");
    merge(&fx, &prerequisite);
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
    assert!(fx.task(&dependent).autostart);
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap()[0].status,
        OperatorQuestionStatus::Withdrawn
    );
}

#[test]
fn another_unfinished_prerequisite_keeps_the_dependency_hold() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    let other = fx.chore("Another required fix");
    fx.sql(&format!(
        "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
        VALUES ('{dependent}', '{other}', '1')"
    ));
    merge(&fx, &prerequisite);
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap()[0].status,
        OperatorQuestionStatus::Withdrawn
    );
    fx.db
        .update_work_item(
            &other,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
}

#[test]
fn archived_prerequisite_withdraws_merge_card_without_claiming_a_merge() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    // Direct answer before reconciliation still refuses (never claims a merge).
    fx.sql(&format!(
        "UPDATE tasks SET status = 'archived' WHERE id = '{prerequisite}'"
    ));
    let error = fx
        .db
        .answer_operator_question_with(&dependent, OperatorAnswer::YesNo { value: true }, &fx.checker)
        .unwrap_err();
    assert!(error.to_string().contains("not in review"), "{error:#}");
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );

    // Reconciliation (via sweep or archive cascade) withdraws the obsolete merge
    // card with `prerequisite_archived`, without fabricating an owner answer,
    // and restores/releases the dependent.
    assert_eq!(
        fx.db.try_reconcile_dependency_if_resolved(&dependent).unwrap(),
        DependencyUnblockOutcome::Unblocked
    );
    let question = fx.db.list_operator_questions(&dependent).unwrap().remove(0);
    assert_eq!(question.status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(question.withdrawn_reason.as_deref(), Some("prerequisite_archived"));
    assert!(question.answer.is_none());
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
}

#[test]
fn archiving_prerequisite_with_separate_hold_withdraws_card_and_restores_hold() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "ci_failure", "2");
    fx.db
        .update_work_item(
            &prerequisite,
            WorkItemPatch {
                status: Some("archived".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let question = fx.db.list_operator_questions(&dependent).unwrap().remove(0);
    assert_eq!(question.status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(question.withdrawn_reason.as_deref(), Some("prerequisite_archived"));
    assert!(question.answer.is_none());
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure"));
    assert_eq!(task.blocked_detail.as_deref(), Some("Original hold"));
}

#[test]
fn completed_wait_question_uses_existing_edge_resolution_and_continuation() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    // Represent a legacy wait card filed before its edge was recorded.
    let conn = fx.db.connect().unwrap();
    conn.execute(
        "UPDATE operator_questions SET question_json = json_set(question_json, '$.answer_type', json(?2))
        WHERE work_item_id = ?1",
        params![
            dependent,
            json!({"kind": "link_prerequisite_task", "work_item_id": prerequisite, "name": "Repair green tests"})
                .to_string()
        ],
    )
    .unwrap();
    drop(conn);
    merge(&fx, &prerequisite);
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    assert_eq!(fx.task(&dependent).status, TaskStatus::Todo);
    assert!(fx.task(&dependent).autostart);
    assert!(
        fx.db
            .list_executions(Some(&dependent))
            .unwrap()
            .iter()
            .any(|e| e.kind == ExecutionKind::ChoreImplementation && e.status == ExecutionStatus::Ready)
    );
}

#[test]
fn snapshot_migration_upgrades_existing_database() {
    let (_dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    db.connect()
        .unwrap()
        .execute_batch(
            "DROP TABLE progression_question_prior_state;
        DELETE FROM schema_migrations WHERE id = '20261209_2320_prerequisite_decision_state';",
        )
        .unwrap();
    drop(db);
    let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
    let conn = upgraded.connect().unwrap();
    assert!(crate::schema_init::table_has_column(&conn, "progression_question_prior_state", "state_json").unwrap());
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261209_2320_prerequisite_decision_state'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn a_dependent_pr_returns_to_review_for_progression_after_its_prerequisite_merges() {
    let fx = fx();
    let prerequisite = fx.pr_item("Test prerequisite", "pass");
    let dependent = fx.pr_item("Dependent PR", "fail");
    fx.sql(&format!(
        "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
        VALUES ('{dependent}', '{prerequisite}', '1')"
    ));
    let run = file_merge_question(&fx, &dependent, &prerequisite, "2");
    fx.db.finish_progression_declared(&run).unwrap();
    merge(&fx, &prerequisite);
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::InReview);
    assert!(task.blocked_reason.is_none());
    assert_eq!(task.ci_required_state.as_deref(), Some("fail"));
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap()[0].status,
        OperatorQuestionStatus::Withdrawn
    );
    let conn = fx.db.connect().unwrap();
    let waived: bool = conn
        .query_row(
            "SELECT progression_grace_waived_at IS NOT NULL FROM tasks WHERE id = ?1",
            [&dependent],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        waived,
        "progression must reconsider remaining CI/rebase work without another age delay"
    );
}

#[test]
fn shared_merge_decision_releases_both_dependents() {
    let fx = fx();
    let (first, prerequisite) = waiting_question(&fx, "dependency", "2");
    let second = fx.chore("Second dependent");
    fx.sql(&format!("UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency', autostart = 1 WHERE id = '{second}';
        INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at) VALUES ('{second}', '{prerequisite}', '1')"));
    let run = file_merge_question(&fx, &second, &prerequisite, "2");
    fx.db.finish_progression_declared(&run).unwrap();
    let first_question = fx.db.list_operator_questions(&first).unwrap()[0].question.id.clone();
    // Use the persisted shared-card representation so each dependent keeps its
    // own execution and snapshot regardless of which is visited first.
    fx.sql(&format!("UPDATE operator_questions SET status = 'withdrawn' WHERE work_item_id = '{second}';
        INSERT INTO operator_question_links (id, canonical_question_id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
        SELECT 'oql_shared_completion', '{first_question}', work_item_id, execution_id, proposal_id, question_json, 'open', created_at
        FROM operator_questions WHERE work_item_id = '{second}'"));
    merge(&fx, &prerequisite);
    for dependent in [&first, &second] {
        assert_eq!(fx.task(dependent).status, TaskStatus::Todo);
        assert!(fx.task(dependent).autostart);
        assert!(
            fx.db
                .list_operator_questions(dependent)
                .unwrap()
                .iter()
                .all(|q| q.status != OperatorQuestionStatus::Open)
        );
    }
}

#[test]
fn completion_preserves_an_unrelated_question_queued_behind_the_obsolete_card() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    fx.sql(&format!("INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at)
        SELECT 'oq_other_decision', work_item_id, json_set(question_json, '$.text', 'Keep the stricter policy?'), 'pending_gatekeeper', created_at
        FROM operator_questions WHERE work_item_id = '{dependent}'"));
    merge(&fx, &prerequisite);
    let questions = fx.db.list_operator_questions(&dependent).unwrap();
    assert!(
        questions
            .iter()
            .any(|q| q.question.id == "oq_other_decision" && q.status == OperatorQuestionStatus::Open)
    );
    assert!(
        questions
            .iter()
            .any(|q| q.withdrawn_reason.as_deref() == Some("prerequisite_completed"))
    );
    assert_eq!(
        fx.task(&dependent).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

#[test]
fn structured_wait_preserves_unrelated_queued_decision_when_prerequisite_completes() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    let conn = fx.db.connect().unwrap();
    conn.execute(
        "UPDATE operator_questions SET question_json = json_set(question_json, '$.answer_type', json(?2))
         WHERE work_item_id = ?1",
        params![
            dependent,
            json!({"kind": "link_prerequisite_task", "work_item_id": prerequisite, "name": "Repair green tests"})
                .to_string()
        ],
    )
    .unwrap();
    drop(conn);
    fx.sql(&format!(
        "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at)
         SELECT 'oq_other_after_wait', work_item_id,
                json_set(json_set(question_json, '$.text', 'Keep the stricter policy?'),
                         '$.answer_type', json('{{\"kind\":\"yes_no\"}}')),
                'pending_gatekeeper', created_at
         FROM operator_questions WHERE work_item_id = '{dependent}'"
    ));
    merge(&fx, &prerequisite);
    let questions = fx.db.list_operator_questions(&dependent).unwrap();
    assert!(
        questions
            .iter()
            .any(|q| q.question.id == "oq_other_after_wait" && q.status == OperatorQuestionStatus::Open),
        "unrelated queued decision must stay answerable: {questions:?}"
    );
    assert!(
        questions
            .iter()
            .any(|q| { q.question.id != "oq_other_after_wait" && q.status == OperatorQuestionStatus::Answered }),
        "structured wait question should be answered: {questions:?}"
    );
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(!task.autostart);
    assert!(
        fx.db
            .list_executions(Some(&dependent))
            .unwrap()
            .iter()
            .all(|e| e.kind != ExecutionKind::ChoreImplementation),
        "work must stay held while the unrelated decision is unanswered"
    );
}

#[test]
fn progression_structured_wait_preserves_independent_ci_failure_hold_and_autostart() {
    let fx = fx();
    let prerequisite = fx.pr_item("Repair green tests", "pass");
    let dependent = fx.chore("Fix CI on dependent");
    fx.sql(&format!(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure',
         blocked_detail = 'Original CI hold', autostart = 0, last_status_actor = 'engine'
         WHERE id = '{dependent}';
         INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
         VALUES ('{dependent}', '{prerequisite}', '1')"
    ));
    let run = file_merge_question(&fx, &dependent, &prerequisite, "2");
    fx.db.finish_progression_declared(&run).unwrap();
    let conn = fx.db.connect().unwrap();
    conn.execute(
        "UPDATE operator_questions SET question_json = json_set(question_json, '$.answer_type', json(?2))
         WHERE work_item_id = ?1",
        params![
            dependent,
            json!({"kind": "link_prerequisite_task", "work_item_id": prerequisite, "name": "Repair green tests"})
                .to_string()
        ],
    )
    .unwrap();
    drop(conn);
    merge(&fx, &prerequisite);
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure"));
    assert_eq!(task.blocked_detail.as_deref(), Some("Original CI hold"));
    assert!(!task.autostart, "autostart must remain disabled");
    assert!(
        fx.db
            .list_executions(Some(&dependent))
            .unwrap()
            .iter()
            .all(|e| e.kind != ExecutionKind::ChoreImplementation)
    );
}

#[test]
fn card_only_reconciliation_reports_decision_reconciled_not_unblocked() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "ci_failure", "2");
    fx.sql(&format!("UPDATE tasks SET status = 'done' WHERE id = '{prerequisite}'"));
    assert_eq!(
        fx.db.try_reconcile_dependency_if_resolved(&dependent).unwrap(),
        DependencyUnblockOutcome::DecisionReconciled
    );
    assert_eq!(fx.task(&dependent).status, TaskStatus::Blocked);
    assert_eq!(fx.task(&dependent).blocked_reason.as_deref(), Some("ci_failure"));
    assert_eq!(
        fx.db.try_reconcile_dependency_if_resolved(&dependent).unwrap(),
        DependencyUnblockOutcome::Nothing
    );
    assert!(!fx.db.try_unblock_dependency_if_resolved(&dependent).unwrap());
}

#[test]
fn gatekeeper_parked_merge_card_is_withdrawn_and_event_resolved_on_completion() {
    merge_card_completion(false);
}

#[test]
fn gatekeeper_forwards_merge_card_with_truthful_keep_waiting_decline() {
    merge_card_completion(true);
}

fn merge_card_completion(forward: bool) {
    let fx = fx();
    let prerequisite = fx.pr_item("Repair green tests", "pass");
    let dependent = fx.chore("Rebase and test through gatekeeper");
    fx.sql(&format!(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency',
         blocked_detail = 'Original hold', autostart = 1, last_status_actor = 'engine'
         WHERE id = '{dependent}';
         INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, created_at)
         VALUES ('{dependent}', '{prerequisite}', '1')"
    ));
    let run = fx.run(&dependent, FINGERPRINT, "S13_revision_chain");
    let payload = json!({
        "outcome": "blocked", "summary": "The prerequisite must land first", "criterion": "2",
        "question": {
            "text": "Merge the test fix and continue?",
            "answer_type": {"kind": "yes_no"},
            "explanation": "Context:\nTests need a prerequisite fix.\nYes:\nMerge the fix and rebase and test the dependent change.\nNo:\nKeep waiting.\nRecommendation:\nI recommend Yes because the prerequisite is ready."
        },
        "answer_actions": [{"answer": "yes", "action": {"kind": "merge", "item": prerequisite}}]
    });
    let canonical = boss_engine_proposal_validation::validate_payload(ProposalKind::RunDone, &payload)
        .unwrap()
        .canonical_json;
    let outcome = fx
        .db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &run,
                work_item_id: &dependent,
                kind: ProposalKind::RunDone,
                payload_json: &canonical,
                idempotency_key: "ask-gatekeeper",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    fx.db.finish_progression_declared(&run).unwrap();
    assert_eq!(
        fx.task(&dependent).blocked_reason.as_deref(),
        Some("awaiting_gatekeeper")
    );
    let event = fx
        .db
        .get_active_gatekeeper_event_for_item(&dependent)
        .unwrap()
        .expect("gatekeeper event should be active");
    assert_eq!(
        fx.db.list_operator_questions(&dependent).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );

    if forward {
        fx.db
            .mark_gatekeeper_event_evaluating(&event.id, Some("merge-forward"))
            .unwrap();
        let question = fx.db.list_operator_questions(&dependent).unwrap().remove(0);
        fx.db
            .resolve_gatekeeper_event(
                &crate::gatekeeper_guard::GatekeeperBinding {
                    event_id: event.id.clone(),
                    spawn_token: "merge-forward".into(),
                },
                "Ask whether to merge the prerequisite or keep waiting",
                boss_protocol::GatekeeperResolution::Forward {
                    text: question.question.text,
                    explanation: question.question.explanation,
                    retry_ci_on_yes: None,
                },
            )
            .unwrap();
        assert_eq!(
            fx.db.list_operator_questions(&dependent).unwrap()[0].status,
            OperatorQuestionStatus::Open
        );
    }

    merge(&fx, &prerequisite);

    let question = fx.db.list_operator_questions(&dependent).unwrap().remove(0);
    assert_eq!(question.status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(question.withdrawn_reason.as_deref(), Some("prerequisite_completed"));
    let stored_event = fx.db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(stored_event.state, GatekeeperEventState::Resolved);
    assert_eq!(
        stored_event.disposition,
        Some(if forward {
            // Forward already resolved the evaluation; withdrawal preserves its history.
            GatekeeperDisposition::Forwarded
        } else {
            GatekeeperDisposition::QuestionWithdrawn
        })
    );
    let task = fx.task(&dependent);
    assert_eq!(task.status, TaskStatus::Todo);
    assert!(task.autostart);
    assert!(task.blocked_reason.is_none());
}

#[test]
fn legacy_restore_refuses_when_audit_derives_blocked_without_valid_reason() {
    let fx = fx();
    let (dependent, prerequisite) = waiting_question(&fx, "dependency", "2");
    // Drop the full snapshot and corrupt the latest progression_question audit
    // entry so its prior blocked_reason is NULL (e.g. from an ambiguous/chained
    // park), which must refuse to restore and leave the card open.
    fx.sql(&format!(
        "DELETE FROM progression_question_prior_state;
         UPDATE task_status_audit SET old_value = NULL
         WHERE work_item_id = '{dependent}' AND property = 'blocked_reason' AND basis = 'progression_question';"
    ));
    merge(&fx, &prerequisite);
    let question = fx.db.list_operator_questions(&dependent).unwrap().remove(0);
    assert_eq!(
        question.status,
        OperatorQuestionStatus::Open,
        "legacy restore with missing prior blocked_reason must leave the card open"
    );
    assert_eq!(
        fx.task(&dependent).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}
