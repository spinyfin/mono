use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use boss_protocol::{AddDependencyInput, ExecutionStatus, FrontendRequest, GatekeeperResolution};

#[test]
fn withdrawn_question_terminalizes_event_and_refuses_all_resolutions() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Withdrawn decision");
    let execution = start_chore_execution(&db, &chore.id);
    let question = sample_question("Keep the current configuration?");
    submit_run_done_question(&db, &execution, &chore.id, &question, true, "withdraw");
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'task_not_parkable' WHERE id = ?1",
            [event.operator_question_id.as_deref().unwrap()],
        )
        .unwrap();
    let stored = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(stored.state, GatekeeperEventState::Resolved);
    assert_eq!(stored.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
    assert_eq!(
        stored.decision_summary.as_deref(),
        Some("question withdrawn: task_not_parkable")
    );
    assert!(stored.resolved_at.is_some());
    assert!(db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().is_none());
    let binding = GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "session".into(),
    };
    for resolution in [
        GatekeeperResolution::Answer {
            answer: Some(OperatorAnswer::YesNo { value: true }),
        },
        GatekeeperResolution::ReBrief {
            description: "Changed brief".into(),
        },
        GatekeeperResolution::PushBack {
            feedback: "Try again".into(),
        },
        GatekeeperResolution::Forward {
            text: question.text.clone(),
            explanation: question.explanation.clone(),
        },
        GatekeeperResolution::RaiseCard {
            on_item: chore.id.clone(),
            question: Box::new(question.clone()),
            complete_item_on_yes: false,
        },
    ] {
        assert_eq!(
            db.resolve_gatekeeper_event(&binding, "Resolution", resolution)
                .unwrap_err()
                .to_string(),
            "question withdrawn: task_not_parkable"
        );
    }
    assert!(db.list_gatekeeper_actions_for_event(&event.id).unwrap().is_empty());
    assert!(
        db.promote_all_active_gatekeeper_events_unavailable()
            .unwrap()
            .is_empty()
    );
    let digest = db.gatekeeper_digest(None, 10).unwrap();
    assert_eq!(
        digest.events[0].event.disposition,
        Some(GatekeeperDisposition::QuestionWithdrawn)
    );
}

#[test]
fn already_linked_prerequisite_answers_before_parkability_and_waits() {
    for background_coordinator in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Wait for prerequisite");
        let prerequisite = create_test_chore(&db, product.id, "Prerequisite");
        let execution = start_chore_execution(&db, &chore.id);
        // Reproduce follow-up gating that already owns the dependency hold while
        // the worker is finishing its declaration.
        let conn = db.connect().unwrap();
        crate::deps::insert_edge(&conn, &chore.id, &prerequisite.id, "blocks", "1").unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
        drop(conn);
        let mut question = sample_question("Wait for prerequisite?");
        question.answer_type = OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: Some(prerequisite.id.clone()),
            existing_pr: None,
            work_item_id: prerequisite.id.clone(),
            name: prerequisite.name.clone(),
            pr_url: None,
        };
        submit_run_done_question(
            &db,
            &execution,
            &chore.id,
            &question,
            background_coordinator,
            "existing-link",
        );
        let completion = db
            .record_worker_awaiting_operator_answer(&execution, "Waiting for prerequisite", &question)
            .unwrap()
            .unwrap();
        assert_eq!(completion.execution.status, ExecutionStatus::Completed);
        assert!(completion.attentions.is_empty());
        let stored = db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, OperatorQuestionStatus::Answered);
        assert_eq!(stored[0].answered_by.as_deref(), Some("dependency_edge"));
        assert_eq!(load_task(&db, &chore.id).blocked_reason.as_deref(), Some("dependency"));
        assert_eq!(
            db.latest_execution_for_work_item(&chore.id).unwrap().unwrap().status,
            ExecutionStatus::WaitingDependency
        );
        assert!(db.list_gatekeeper_events_for_item(&chore.id).unwrap().is_empty());
    }
}

#[test]
fn migration_repairs_stuck_evaluations_and_leaves_passthrough_bypasses() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Legacy withdrawal");
    let execution = start_chore_execution(&db, &chore.id);
    submit_run_done_question(
        &db,
        &execution,
        &chore.id,
        &sample_question("Continue?"),
        true,
        "legacy",
    );
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("DROP TRIGGER gatekeeper_question_withdrawn")
        .unwrap();
    conn.execute(
        "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'task_not_parkable' WHERE id = ?1",
        [event.operator_question_id.as_deref().unwrap()],
    )
    .unwrap();
    conn.execute(
        "UPDATE gatekeeper_events SET state = 'evaluating', disposition = 'passthrough_unavailable' WHERE id = ?1",
        params![event.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gatekeeper_events (
             id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
             task_snapshot_updated_at, task_description_sha256, state, disposition,
             operator_question_id, created_at, started_at, resolved_at)
         VALUES (
             'gk_passthrough_bypass', ?1, ?2, ?3, 'operator_question', '{}',
             '1', 'sha', 'passthrough', 'passthrough_unavailable',
             ?4, '1', '1', '1')",
        params![
            event.work_item_id,
            event.product_id,
            event.execution_id,
            event.operator_question_id.as_deref().unwrap()
        ],
    )
    .unwrap();
    crate::schema_gatekeeper_withdrawal::migrate(&conn).unwrap();
    drop(conn);
    let repaired = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(repaired.state, GatekeeperEventState::Resolved);
    assert_eq!(repaired.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
    assert_eq!(repaired.original_payload_json, event.original_payload_json);
    assert_eq!(
        repaired.decision_summary.as_deref(),
        Some("question withdrawn: task_not_parkable")
    );
    let bypass = db.get_gatekeeper_event("gk_passthrough_bypass").unwrap().unwrap();
    assert_eq!(bypass.state, GatekeeperEventState::Passthrough);
    assert_eq!(bypass.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));
}

#[test]
fn unparkable_passthrough_keeps_bypass_disposition() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Cannot hold card");
    let execution = start_chore_execution(&db, &chore.id);
    submit_run_done_question(
        &db,
        &execution,
        &chore.id,
        &sample_question("Promote while unparkable?"),
        true,
        "bypass-hold",
    );
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    let promoted = db
        .promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughUnavailable)
        .unwrap()
        .expect("unparkable evaluating event must fail open");
    assert_eq!(promoted.disposition, GatekeeperDisposition::PassthroughUnavailable);
    assert!(promoted.question_attention.is_some());
    let stored = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(stored.state, GatekeeperEventState::Passthrough);
    assert_eq!(stored.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));
    let question = db.list_operator_questions(&chore.id).unwrap();
    assert_eq!(question[0].status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(question[0].withdrawn_reason.as_deref(), Some("task_not_parkable"));
}

#[test]
fn dismissing_an_evaluating_question_records_superseded_by_operator() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Human dismisses evaluating card");
    let execution = start_chore_execution(&db, &chore.id);
    submit_run_done_question(
        &db,
        &execution,
        &chore.id,
        &sample_question("Still evaluating?"),
        true,
        "dismiss-eval",
    );
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'dismissed' WHERE id = ?1",
            [event.operator_question_id.as_deref().unwrap()],
        )
        .unwrap();
    let stored = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(stored.state, GatekeeperEventState::Resolved);
    assert_eq!(stored.disposition, Some(GatekeeperDisposition::SupersededByOperator));
}

#[test]
fn matching_edge_added_during_evaluation_answers_and_queues_continuation() {
    for coordinator in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Wait during evaluation");
        let prerequisite = create_test_chore(&db, product.id, "Prerequisite");
        let execution = start_chore_execution(&db, &chore.id);
        let mut question = sample_question("Wait for prerequisite?");
        question.answer_type = OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: Some(prerequisite.id.clone()),
            existing_pr: None,
            work_item_id: prerequisite.id.clone(),
            name: prerequisite.name.clone(),
            pr_url: None,
        };
        submit_run_done_question(&db, &execution, &chore.id, &question, true, "edge-during-evaluation");
        db.record_worker_awaiting_operator_answer(&execution, "Waiting for prerequisite", &question)
            .unwrap()
            .unwrap();
        let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
            .unwrap()
            .unwrap();
        assert_eq!(
            load_task(&db, &chore.id).blocked_reason.as_deref(),
            Some("awaiting_gatekeeper")
        );
        let binding = GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: "session".into(),
        };
        let input = AddDependencyInput {
            dependent: chore.id.clone(),
            prerequisite: prerequisite.id.clone(),
            relation: Some("blocks".into()),
        };
        if coordinator {
            db.apply_gatekeeper_mutation(&binding, FrontendRequest::AddDependency { input }, |_| false)
                .unwrap();
        } else {
            db.add_dependency(input).unwrap();
        }
        let questions = db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].status, OperatorQuestionStatus::Answered);
        assert_eq!(questions[0].answer, Some(OperatorAnswer::YesNo { value: true }));
        assert_eq!(questions[0].answered_by.as_deref(), Some("dependency_edge"));
        let stored = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
        assert_eq!(stored.state, GatekeeperEventState::Resolved);
        assert_eq!(stored.disposition, Some(GatekeeperDisposition::Answered));
        assert_eq!(load_task(&db, &chore.id).blocked_reason.as_deref(), Some("dependency"));
        let continuation = db.latest_execution_for_work_item(&chore.id).unwrap().unwrap();
        assert_ne!(continuation.id, execution);
        assert_eq!(continuation.status, ExecutionStatus::WaitingDependency);
        assert_eq!(
            db.resolve_gatekeeper_event(
                &binding,
                "Wait linked",
                GatekeeperResolution::Answer {
                    answer: Some(OperatorAnswer::YesNo { value: true }),
                }
            )
            .unwrap_err()
            .to_string(),
            "The dependency edge already answered this event."
        );
        let actions = db.list_gatekeeper_actions_for_event(&event.id).unwrap();
        assert_eq!(actions.len(), usize::from(coordinator));
        if coordinator {
            assert_eq!(actions[0].action_kind, GatekeeperActionKind::AddDependency);
        }
    }
}

#[test]
fn forwarding_or_raising_a_card_on_a_closed_item_withdraws_it() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Closed before forward");
    let execution = start_chore_execution(&db, &chore.id);
    let question = sample_question("Approve Closed before forward?");
    submit_run_done_question(&db, &execution, &chore.id, &question, true, "closed-forward");
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&chore.id])
        .unwrap();
    db.resolve_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: "session".into(),
        },
        "Forward after close",
        GatekeeperResolution::Forward {
            text: question.text.clone(),
            explanation: question.explanation.clone(),
        },
    )
    .unwrap();
    let questions = db.list_operator_questions(&chore.id).unwrap();
    assert!(
        questions.iter().all(|q| q.status != OperatorQuestionStatus::Open),
        "a worker card on a closed item must not stay open: {questions:?}"
    );
    let stored = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(stored.state, GatekeeperEventState::Resolved);
    assert_eq!(stored.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
}

#[test]
fn retry_workspace_withdraws_question_files_defect_attention_and_queues_excluded_execution() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Upper comparison job");
    let execution = start_chore_execution(&db, &chore.id);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET preferred_workspace_id = 'isse-agent-002', status = 'failed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'todo', dispatch_failed_reason = 'pane_spawn_failed', dispatch_failed_error = 'foreign .kiro/agents' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    }
    let question = sample_question("Have you moved the leftover Kiro folder out of the isse workspace?");
    submit_run_done_question(&db, &execution, &chore.id, &question, true, "ws-defect-q");
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let outcome = boss_protocol::GatekeeperOutcome {
        situation: "Worker spawn failed on isse-agent-002 due to leftover .kiro/agents.".to_owned(),
        decision: "Retry on a different workspace and exclude isse-agent-002.".to_owned(),
        reason: "Workspace usability is engine/cube responsibility, not an owner chore.".to_owned(),
        actions: vec!["Excluded isse-agent-002 and re-queued execution.".to_owned()],
    };
    db.resolve_structured_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: "session".into(),
        },
        &outcome,
        GatekeeperResolution::RetryWorkspace {
            exclude_workspace_id: "isse-agent-002".to_owned(),
            reason: "kiro configuration integrity mismatch: foreign .kiro/agents".to_owned(),
        },
    )
    .unwrap();

    // Owner question must be withdrawn, never published as open.
    let questions = db.list_operator_questions(&chore.id).unwrap();
    assert!(
        questions.iter().all(|q| q.status == OperatorQuestionStatus::Withdrawn),
        "workspace-state triage must withdraw the owner question: {questions:?}"
    );

    // Engine-defect attention must be open and visible on the work item.
    let attentions = db.list_attention_items_for_work_item(&chore.id).unwrap();
    let defect = attentions
        .iter()
        .find(|a| a.kind == boss_engine_storage_values::attention_kinds::WORKSPACE_STATE_DEFECT_ATTENTION_KIND)
        .expect("expected workspace_state_defect attention");
    assert_eq!(defect.status, "open");
    assert!(defect.title.contains("isse-agent-002"));

    // Task must be unblocked/ready with dispatch_failed_reason cleared and a new Ready execution
    // that excludes the bad workspace and does not pin it.
    let latest = db.latest_execution_for_work_item(&chore.id).unwrap().unwrap();
    assert_ne!(latest.id, execution);
    assert_eq!(latest.status, ExecutionStatus::Ready);
    assert_eq!(latest.preferred_workspace_id, None);
    assert_eq!(
        db.excluded_workspaces_for_execution(&latest.id).unwrap(),
        vec!["isse-agent-002".to_owned()]
    );
}
