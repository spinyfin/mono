use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use boss_protocol::{AddDependencyInput, ExecutionStatus, FrontendRequest, GatekeeperResolution};

#[test]
fn human_wait_coordinator_answers_preserve_authority_and_flag_rollback() {
    for enabled in [true, false] {
        let (_dir, db) = open_db();
        db.set_human_prerequisite_answers(enabled).unwrap();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Rollout decision");
        let execution = start_chore_execution(&db, &chore.id);
        let question = OperatorQuestion {
            answer_type: OperatorAnswerType::YesNoWait {
                name: "Confirm the maintenance window".into(),
                brief: "A person confirms the maintenance window is open.".into(),
            },
            ..sample_question("Proceed with the rollout now?")
        };
        submit_run_done_question(&db, &execution, &chore.id, &question, true, "human-wait");
        let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
            .unwrap()
            .unwrap();
        let binding = GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: "session".into(),
        };
        let no = db.resolve_gatekeeper_event(
            &binding,
            "Wait for confirmation",
            GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::YesNo { value: false }),
            },
        );
        if enabled {
            assert!(no.unwrap_err().to_string().contains("require the human"));
            db.resolve_gatekeeper_event(
                &binding,
                "The window is confirmed",
                GatekeeperResolution::Answer {
                    answer: Some(OperatorAnswer::YesNo { value: true }),
                },
            )
            .unwrap();
        } else {
            no.unwrap();
        }
        assert_eq!(
            db.get_gatekeeper_event(&event.id).unwrap().unwrap().disposition,
            Some(GatekeeperDisposition::Answered)
        );
        let task = load_task(&db, &chore.id);
        assert!(task.blocked_reason.is_none());
        assert!(task.operator_question.is_none());
        let gates: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks WHERE human_driven = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(gates, 0);
    }
}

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
            retry_ci_on_yes: None,
        },
        GatekeeperResolution::RaiseCard {
            on_item: chore.id.clone(),
            question: Box::new(question.clone()),
            complete_item_on_yes: false,
            retry_ci_on_yes: None,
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
            retry_ci_on_yes: None,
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

fn setup_pre_start_spawn_failure(db: &WorkDb, chore_id: &str, workspace_id: &str) -> String {
    let exec = create_ready_chore_execution(db, chore_id.to_owned());
    let (_, run) = db
        .start_execution_run(
            &exec.id,
            "w",
            "s",
            &format!("lease-{workspace_id}"),
            workspace_id,
            &format!("/tmp/{workspace_id}"),
        )
        .unwrap();
    db.finish_execution_run(
        crate::FinishExecutionRunInput::builder()
            .execution_id(&exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Failed)
            .run_status("failed")
            .error_text("foreign .kiro/agents")
            .increment_pre_start_failure_count(true)
            .record_last_error(true)
            .build(),
    )
    .unwrap();
    assert!(
        db.claim_execution_workspace_release(&exec.id, &format!("lease-{workspace_id}"))
            .unwrap()
    );
    db.finish_execution_workspace_release(&db.get_execution(&exec.id).unwrap())
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET preferred_workspace_id = ?2 WHERE id = ?1",
        params![&exec.id, workspace_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'todo', dispatch_failed_reason = 'pane_spawn_failed', dispatch_failed_error = 'foreign .kiro/agents' WHERE id = ?1",
        [chore_id],
    )
    .unwrap();
    exec.id
}

fn start_progression_execution(db: &WorkDb, chore_id: &str) -> String {
    let exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(chore_id.to_owned())
                .kind(boss_protocol::ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    db.start_execution_run(&exec.id, "prog-w", "prog-s", "prog-lease", "prog-ws", "/tmp/prog-ws")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET progression_neighbourhood = ?2 WHERE id = ?1",
            params![&exec.id, serde_json::json!([chore_id]).to_string()],
        )
        .unwrap();
    exec.id
}

fn sample_retry_outcome() -> boss_protocol::GatekeeperOutcome {
    boss_protocol::GatekeeperOutcome {
        situation: "Worker spawn failed due to workspace state.".to_owned(),
        decision: "Retry on a different workspace and exclude the defective workspace.".to_owned(),
        reason: "Workspace usability is engine/cube responsibility, not an owner chore.".to_owned(),
        actions: vec!["Excluded defective workspace and re-queued execution.".to_owned()],
    }
}

#[test]
fn retry_workspace_withdraws_question_files_defect_attention_and_queues_excluded_execution() {
    for before_run_start in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Upper comparison job");
        let execution = if before_run_start {
            let exec = create_ready_chore_execution(&db, chore.id.clone());
            db.restore_execution_workspace(&exec.id, "lease", Some("isse-agent-002"), Some("/tmp/ws"))
                .unwrap();
            assert!(db.claim_execution_workspace_release(&exec.id, "lease").unwrap());
            db.finish_execution_workspace_release(&db.get_execution(&exec.id).unwrap())
                .unwrap();
            db.record_pre_start_failure_on_workspace(
                &exec.id,
                "w",
                None,
                Some("isse-agent-002"),
                "foreign .kiro/agents",
                &[],
            )
            .unwrap();
            exec.id
        } else {
            setup_pre_start_spawn_failure(&db, &chore.id, "isse-agent-002")
        };
        assert!(db.get_execution(&execution).unwrap().cube_workspace_id.is_none());
        let question = sample_question("Have you moved the leftover Kiro folder out of the isse workspace?");
        submit_run_done_question(&db, &execution, &chore.id, &question, true, "ws-defect-q");
        let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
            .unwrap()
            .unwrap();
        db.resolve_structured_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event.id.clone(),
                spawn_token: "session".into(),
            },
            &sample_retry_outcome(),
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
}

#[test]
fn retry_workspace_allows_progression_card_with_self_start_action_and_refuses_other_bound_actions() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Progression self-start job");
    let other_chore = create_test_chore(&db, product.id, "Other job");
    let failed = setup_pre_start_spawn_failure(&db, &chore.id, "isse-agent-002");

    // Progression run raises a Yes/No card with `yes=start <chore.id>`.
    let prog_exec = start_progression_execution(&db, &chore.id);
    let question = sample_question("Retry the job after workspace spawn failed?");
    let mut payload = serde_json::to_value(RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on isse-agent-002".to_owned(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    payload["criterion"] = serde_json::json!("2");
    payload["answer_actions"] = serde_json::json!([
        {"answer": "yes", "action": {"kind": "start", "item": chore.id}}
    ]);
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &prog_exec,
            work_item_id: &chore.id,
            kind: ProposalKind::RunDone,
            payload_json: &payload.to_string(),
            idempotency_key: "prog-self-start",
        },
        ProposalApplyFlags {
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    db.resolve_structured_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: "session".into(),
        },
        &sample_retry_outcome(),
        GatekeeperResolution::RetryWorkspace {
            exclude_workspace_id: "isse-agent-002".to_owned(),
            reason: "foreign .kiro/agents".to_owned(),
        },
    )
    .unwrap();
    assert!(
        db.list_operator_questions(&chore.id)
            .unwrap()
            .iter()
            .all(|q| q.status == OperatorQuestionStatus::Withdrawn)
    );
    let retried = db.latest_execution_for_work_item(&chore.id).unwrap().unwrap();
    let defect = db
        .list_attention_items_for_work_item(&chore.id)
        .unwrap()
        .into_iter()
        .find(|a| a.kind == boss_engine_storage_values::attention_kinds::WORKSPACE_STATE_DEFECT_ATTENTION_KIND)
        .unwrap();
    assert!(defect.body_markdown.contains(&format!("(execution `{failed}`)")));
    assert!(!defect.body_markdown.contains(&format!("(execution `{prog_exec}`)")));
    assert!(defect.body_markdown.contains("queued a retry"));
    assert_eq!(retried.status, ExecutionStatus::Ready);
    assert_eq!(
        db.excluded_workspaces_for_execution(&retried.id).unwrap(),
        vec!["isse-agent-002".to_owned()]
    );

    // A bound action targeting another item (or a non-start action) remains human-only.
    let _failed2 = setup_pre_start_spawn_failure(&db, &other_chore.id, "isse-agent-004");
    let prog_exec2 = start_progression_execution(&db, &other_chore.id);
    let mut payload2 = serde_json::to_value(RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on isse-agent-004".to_owned(),
        question: Some(question),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    payload2["criterion"] = serde_json::json!("2");
    payload2["answer_actions"] = serde_json::json!([
        {"answer": "yes", "action": {"kind": "set_priority", "item": other_chore.id, "priority": "high"}}
    ]);
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &prog_exec2,
            work_item_id: &other_chore.id,
            kind: ProposalKind::RunDone,
            payload_json: &payload2.to_string(),
            idempotency_key: "prog-other-start",
        },
        ProposalApplyFlags {
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let event2 = db
        .get_active_gatekeeper_event_for_item(&other_chore.id)
        .unwrap()
        .unwrap();
    db.mark_gatekeeper_event_evaluating(&event2.id, Some("session"))
        .unwrap()
        .unwrap();
    let err = db
        .resolve_structured_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event2.id.clone(),
                spawn_token: "session".into(),
            },
            &sample_retry_outcome(),
            GatekeeperResolution::RetryWorkspace {
                exclude_workspace_id: "isse-agent-004".to_owned(),
                reason: "foreign .kiro/agents".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .map(|e| e.reason),
        Some(boss_protocol::GatekeeperRefusal::HumanOnly)
    );
}

#[test]
fn retry_workspace_refuses_without_matching_spawn_failure_or_with_owner_only_dispositions_or_when_unqueueable() {
    use boss_protocol::{ChoiceDisposition, GatekeeperRefusal, OperatorChoiceOption};

    // 1. A transient failure followed by a successful spawn does not make a product decision retryable.
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Product decision");
    let ready = create_ready_chore_execution(&db, chore.id.clone());
    db.record_pre_start_failure_on_workspace(
        &ready.id,
        "w",
        None,
        Some("ws-a"),
        "transient positioning failure",
        &[std::time::Duration::ZERO],
    )
    .unwrap();
    db.start_execution_run(&ready.id, "w", "s", "lease-b", "ws-b", "/tmp/ws-b")
        .unwrap();
    let execution = ready.id;
    let question = sample_question("Should we ship option A or B?");
    submit_run_done_question(&db, &execution, &chore.id, &question, true, "prod-decision");
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let err = db
        .resolve_structured_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event.id.clone(),
                spawn_token: "session".into(),
            },
            &sample_retry_outcome(),
            GatekeeperResolution::RetryWorkspace {
                exclude_workspace_id: "ws-b".to_owned(),
                reason: "bogus workspace defect".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .map(|e| e.reason),
        Some(GatekeeperRefusal::InvalidResolution)
    );
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );

    // 2. Pre-start spawn failure on isse-agent-002, but excluding an unrelated workspace is refused.
    let chore2 = create_test_chore(&db, product.id.clone(), "Wrong workspace");
    let failed2 = setup_pre_start_spawn_failure(&db, &chore2.id, "isse-agent-002");
    submit_run_done_question(&db, &failed2, &chore2.id, &question, true, "wrong-ws");
    let event2 = db.get_active_gatekeeper_event_for_item(&chore2.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event2.id, Some("session"))
        .unwrap()
        .unwrap();
    let err2 = db
        .resolve_structured_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event2.id.clone(),
                spawn_token: "session".into(),
            },
            &sample_retry_outcome(),
            GatekeeperResolution::RetryWorkspace {
                exclude_workspace_id: "isse-agent-999".to_owned(),
                reason: "foreign .kiro/agents".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        err2.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .map(|e| e.reason),
        Some(GatekeeperRefusal::InvalidResolution)
    );

    // 3. Multiple-choice card offering an owner-only disposition (Park) is refused as HumanOnly.
    let chore3 = create_test_chore(&db, product.id.clone(), "Owner disposition card");
    let failed3 = setup_pre_start_spawn_failure(&db, &chore3.id, "isse-agent-005");
    let mc_question = OperatorQuestion {
        text: "Retry or park this item?".to_owned(),
        explanation: "Context:\nSpawn failed.\n\nRecommendation:\nRetry.".to_owned(),
        answer_type: OperatorAnswerType::MultipleChoice {
            choices: vec!["Retry".to_owned(), "Park".to_owned()],
            options: vec![
                OperatorChoiceOption {
                    label: "Retry".to_owned(),
                    disposition: ChoiceDisposition::Resume,
                    target: None,
                    addendum: None,
                },
                OperatorChoiceOption {
                    label: "Park".to_owned(),
                    disposition: ChoiceDisposition::Park,
                    target: None,
                    addendum: None,
                },
            ],
            scope_deferral: None,
        },
    };
    submit_run_done_question(&db, &failed3, &chore3.id, &mc_question, true, "mc-park");
    let event3 = db.get_active_gatekeeper_event_for_item(&chore3.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event3.id, Some("session"))
        .unwrap()
        .unwrap();
    let err3 = db
        .resolve_structured_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event3.id.clone(),
                spawn_token: "session".into(),
            },
            &sample_retry_outcome(),
            GatekeeperResolution::RetryWorkspace {
                exclude_workspace_id: "isse-agent-005".to_owned(),
                reason: "foreign .kiro/agents".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        err3.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .map(|e| e.reason),
        Some(GatekeeperRefusal::HumanOnly)
    );

    // 4. Closed / unqueueable work item refuses instead of reporting a fake re-dispatch.
    let chore4 = create_test_chore(&db, product.id, "Closed item");
    let failed4 = setup_pre_start_spawn_failure(&db, &chore4.id, "isse-agent-006");
    submit_run_done_question(&db, &failed4, &chore4.id, &question, true, "closed-unqueueable");
    let event4 = db.get_active_gatekeeper_event_for_item(&chore4.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event4.id, Some("session"))
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&chore4.id])
        .unwrap();
    let err4 = db
        .resolve_structured_gatekeeper_event(
            &GatekeeperBinding {
                event_id: event4.id.clone(),
                spawn_token: "session".into(),
            },
            &sample_retry_outcome(),
            GatekeeperResolution::RetryWorkspace {
                exclude_workspace_id: "isse-agent-006".to_owned(),
                reason: "foreign .kiro/agents".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        err4.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .map(|e| e.reason),
        Some(GatekeeperRefusal::InvalidResolution)
    );
    assert!(
        db.list_attention_items_for_work_item(&chore4.id)
            .unwrap()
            .into_iter()
            .all(|a| a.kind != boss_engine_storage_values::attention_kinds::WORKSPACE_STATE_DEFECT_ATTENTION_KIND)
    );
}

#[test]
fn retry_workspace_carries_over_exclusions_and_records_both_defects_across_progression_retries() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Two bad workspaces");

    // Attempt 1 fails on ws_a; progression run 1 raises an event.
    let _exec1 = setup_pre_start_spawn_failure(&db, &chore.id, "ws-a");
    let prog1 = start_progression_execution(&db, &chore.id);
    let q1 = sample_question("Retry after ws-a failed?");
    let mut p1 = serde_json::to_value(RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on ws-a".to_owned(),
        question: Some(q1),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    p1["criterion"] = serde_json::json!("3");
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &prog1,
            work_item_id: &chore.id,
            kind: ProposalKind::RunDone,
            payload_json: &p1.to_string(),
            idempotency_key: "prog-retry-1",
        },
        ProposalApplyFlags {
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let event1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event1.id, Some("session"))
        .unwrap()
        .unwrap();
    db.resolve_structured_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event1.id.clone(),
            spawn_token: "session".into(),
        },
        &sample_retry_outcome(),
        GatekeeperResolution::RetryWorkspace {
            exclude_workspace_id: "ws-a".to_owned(),
            reason: "foreign .kiro/agents on ws-a".to_owned(),
        },
    )
    .unwrap();
    let exec2 = db.latest_execution_for_work_item(&chore.id).unwrap().unwrap();
    assert_eq!(
        db.excluded_workspaces_for_execution(&exec2.id).unwrap(),
        vec!["ws-a".to_owned()]
    );

    // Attempt 2 (exec2) fails pre-start on ws-b; progression run 2 raises the next event.
    let (_, run2) = db
        .start_execution_run(&exec2.id, "w", "s", "lease-ws-b", "ws-b", "/tmp/ws-b")
        .unwrap();
    db.finish_execution_run(
        crate::FinishExecutionRunInput::builder()
            .execution_id(&exec2.id)
            .run_id(&run2.id)
            .execution_status(ExecutionStatus::Failed)
            .run_status("failed")
            .error_text("corrupt jj state on ws-b")
            .increment_pre_start_failure_count(true)
            .record_last_error(true)
            .build(),
    )
    .unwrap();
    let prog2 = start_progression_execution(&db, &chore.id);
    let q2 = sample_question("Retry after ws-b failed?");
    let mut p2 = serde_json::to_value(RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on ws-b".to_owned(),
        question: Some(q2),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    p2["criterion"] = serde_json::json!("3");
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &prog2,
            work_item_id: &chore.id,
            kind: ProposalKind::RunDone,
            payload_json: &p2.to_string(),
            idempotency_key: "prog-retry-2",
        },
        ProposalApplyFlags {
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let event2 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event2.id, Some("session"))
        .unwrap()
        .unwrap();
    db.resolve_structured_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event2.id.clone(),
            spawn_token: "session".into(),
        },
        &sample_retry_outcome(),
        GatekeeperResolution::RetryWorkspace {
            exclude_workspace_id: "ws-b".to_owned(),
            reason: "corrupt jj state on ws-b".to_owned(),
        },
    )
    .unwrap();

    // Exec 3 must exclude BOTH ws-a and ws-b.
    let exec3 = db.latest_execution_for_work_item(&chore.id).unwrap().unwrap();
    assert_ne!(exec3.id, exec2.id);
    let excluded = db.excluded_workspaces_for_execution(&exec3.id).unwrap();
    assert_eq!(excluded, vec!["ws-a".to_owned(), "ws-b".to_owned()]);

    // The open workspace_state_defect attention must retain both workspaces and reasons.
    let attentions = db.list_attention_items_for_work_item(&chore.id).unwrap();
    let defect = attentions
        .iter()
        .find(|a| a.kind == boss_engine_storage_values::attention_kinds::WORKSPACE_STATE_DEFECT_ATTENTION_KIND)
        .expect("expected workspace_state_defect attention");
    assert_eq!(defect.status, "open");
    assert!(defect.title.contains("ws-b"), "title: {}", defect.title);
    assert!(defect.body_markdown.contains("ws-a"), "body: {}", defect.body_markdown);
    assert!(
        defect.body_markdown.contains("foreign .kiro/agents on ws-a"),
        "body: {}",
        defect.body_markdown
    );
    assert!(defect.body_markdown.contains("ws-b"), "body: {}", defect.body_markdown);
    assert!(
        defect.body_markdown.contains("corrupt jj state on ws-b"),
        "body: {}",
        defect.body_markdown
    );
}

#[test]
fn retry_workspace_respects_kill_switch_in_transaction() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Kill switch test");
    let execution = setup_pre_start_spawn_failure(&db, &chore.id, "isse-agent-002");
    let question = sample_question("Retry on another workspace?");
    submit_run_done_question(&db, &execution, &chore.id, &question, true, "ws-kill-switch");
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "session".into(),
    };

    // Flag off: refused as HumanOnly, question remains pending.
    db.set_bg_coordinator_workspace_retry(false).unwrap();
    let err = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &sample_retry_outcome(),
            GatekeeperResolution::RetryWorkspace {
                exclude_workspace_id: "isse-agent-002".to_owned(),
                reason: "foreign .kiro/agents".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .map(|e| e.reason),
        Some(boss_protocol::GatekeeperRefusal::HumanOnly)
    );
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );

    // Flag back on: succeeds.
    db.set_bg_coordinator_workspace_retry(true).unwrap();
    db.resolve_structured_gatekeeper_event(
        &binding,
        &sample_retry_outcome(),
        GatekeeperResolution::RetryWorkspace {
            exclude_workspace_id: "isse-agent-002".to_owned(),
            reason: "foreign .kiro/agents".to_owned(),
        },
    )
    .unwrap();
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Withdrawn
    );
}
