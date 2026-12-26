use super::*;

const PR: &str = "https://github.com/example/repo/pull/42";

fn stopped(db: &WorkDb, bound: bool, draft: bool) -> (Task, GatekeeperBinding) {
    stopped_kind(db, bound, draft, false)
}

fn stopped_kind(db: &WorkDb, bound: bool, draft: bool, design: bool) -> (Task, GatekeeperBinding) {
    let product = create_test_product(db);
    let original = work(db, product.id, "Finish service integration");
    let exec = create_ready_chore_execution(db, original.id.clone());
    if design {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET kind = 'design' WHERE id = ?1", [&original.id])
            .unwrap();
        conn.execute(
            "UPDATE work_executions SET kind = 'project_design' WHERE id = ?1",
            [&exec.id],
        )
        .unwrap();
    }
    if bound {
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![original.id, PR])
            .unwrap();
    }
    if draft {
        db.create_attention_item(
            CreateAttentionItemInput::builder()
                .execution_id(exec.id.clone())
                .kind(boss_engine_storage_values::attention_kinds::PR_DRAFT_UNPUBLISHED)
                .title("PR remains a draft")
                .body_markdown("The worker could not finish validation.")
                .build(),
        )
        .unwrap();
    }
    fail(db, &original, &exec.id, BLOCKER);
    let event = db.get_active_gatekeeper_event_for_item(&original.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    (
        task(db, &original.id),
        GatekeeperBinding {
            event_id: event.id,
            spawn_token: "session".into(),
        },
    )
}

#[test]
fn rebrief_queues_the_new_instructions_on_the_same_pr_before_withdrawing_question() {
    for (bound, draft, design) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let (_dir, db) = open_db();
        let db = db.with_pr_state_checker(Arc::new(crate::pr_state::StaticPrStateChecker(PrOpenState::Open)));
        let (original, binding) = stopped_kind(&db, bound, draft, design);
        let event = db.gatekeeper_event_detail(&binding.event_id).unwrap();
        assert!(
            serde_json::to_string(&event)
                .unwrap()
                .contains("CI runner lost its disk")
        );
        let brief = "Use the existing test service fixture and finish validation.";
        let effects = db
            .resolve_structured_gatekeeper_event_with_effects(
                &binding,
                &boss_protocol::GatekeeperOutcome {
                    situation: "Worker could not finish".into(),
                    decision: "Continue with corrected instructions".into(),
                    reason: "The existing fixture supplies the missing service".into(),
                    actions: vec!["Rewrote the brief and queued the continuation".into()],
                },
                GatekeeperResolution::ReBrief {
                    description: brief.into(),
                },
            )
            .unwrap();
        assert!(effects.kick_scheduler);
        assert_no_card(&db, &original.id);
        let conn = db.connect().unwrap();
        let target: String = if bound {
            conn.query_row(
                "SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'",
                [&original.id],
                |r| r.get(0),
            )
            .unwrap()
        } else {
            original.id.clone()
        };
        let continuation = query_latest_execution_for_work_item(&conn, &target).unwrap().unwrap();
        drop(conn);
        assert_eq!(continuation.status, ExecutionStatus::Ready);
        assert_eq!(continuation.pr_url.as_deref(), bound.then_some(PR));
        assert!(task(&db, &target).description.contains(brief));
        if bound {
            // Revision briefs normalize their surrounding whitespace, while
            // retaining the complete worker explanation within the brief.
            assert_eq!(
                task(&db, &target).description,
                format!("{brief}\n\n## Previous worker's explanation\n\n{}", BLOCKER.trim_end()),
                "bound={bound}, draft={draft}, design={design}",
            );
            assert_eq!(task(&db, &original.id).pr_url.as_deref(), Some(PR));
            assert_eq!(task(&db, &original.id).status, TaskStatus::InReview);
        }
        db.start_execution_run(
            &continuation.id,
            "worker",
            "continued",
            "lease",
            "workspace",
            "/tmp/workspace",
        )
        .unwrap();
        assert_eq!(
            query_execution(&db.connect().unwrap(), &continuation.id)
                .unwrap()
                .unwrap()
                .status,
            ExecutionStatus::Running
        );
    }
}

#[test]
fn refused_pr_continuation_rolls_back_question_withdrawal_and_brief() {
    let (_dir, db) = open_db();
    let db = db.with_pr_state_checker(Arc::new(crate::pr_state::StaticPrStateChecker(
        PrOpenState::ClosedUnmerged,
    )));
    let (original, binding) = stopped(&db, true, true);
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Repair the service fixture",
            GatekeeperResolution::ReBrief {
                description: "Use the test service fixture.".into(),
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("closed"), "{err:#}");
    let retained = task(&db, &original.id);
    assert_eq!(retained.description, original.description);
    assert_eq!(retained.blocked_reason.as_deref(), Some("awaiting_gatekeeper"));
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_some());
    let conn = db.connect().unwrap();
    let question_status: String = conn
        .query_row(
            "SELECT status FROM operator_questions WHERE work_item_id = ?1",
            [&original.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(question_status, "pending_gatekeeper");
    drop(conn);
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn a_missing_repository_cannot_silently_retire_the_stop_question() {
    let (_dir, db) = open_db();
    let (original, binding) = stopped(&db, false, false);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET repo_remote_url = NULL WHERE id = ?1",
            [&original.product_id],
        )
        .unwrap();
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Repair the fixture",
            GatekeeperResolution::ReBrief {
                description: "Use the existing test fixture.".into(),
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("could not be queued"), "{err:#}");
    assert_eq!(task(&db, &original.id).description, original.description);
    assert_eq!(
        task(&db, &original.id).blocked_reason.as_deref(),
        Some("awaiting_gatekeeper")
    );
    assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_some());
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn unchanged_coordinator_retry_keeps_the_stop_decision() {
    let (_dir, db) = open_db();
    let (original, binding) = stopped(&db, false, false);
    for resolution in [
        GatekeeperResolution::Rerun,
        GatekeeperResolution::ReBrief {
            description: original.description.clone(),
        },
    ] {
        let err = db.resolve_gatekeeper_event(&binding, "Retry", resolution).unwrap_err();
        assert!(err.to_string().contains("unchanged"), "{err:#}");
        assert!(db.get_active_gatekeeper_event_for_item(&original.id).unwrap().is_some());
        assert!(queued(&db, &original.id).is_empty());
    }
}

#[test]
fn the_offered_owner_action_queues_a_run_after_instructions_are_added() {
    for (bound, draft, design) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let (_dir, db) = open_db();
        let db = db.with_pr_state_checker(Arc::new(crate::pr_state::StaticPrStateChecker(PrOpenState::Open)));
        let (original, _) = stopped_kind(&db, bound, draft, design);
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        let held = task(&db, &original.id);
        assert_eq!(held.status, TaskStatus::Blocked);
        let question = held.operator_question.unwrap();
        assert_eq!(question.run_summary.as_deref(), Some(BLOCKER));
        let action = if bound {
            "Continue on PR"
        } else {
            "Edit brief and re-run"
        };
        assert_eq!(
            question.answer_type.choice_disposition(action),
            Some(ChoiceDisposition::Resume)
        );
        if bound {
            assert_eq!(question.answer_type.choice_disposition("Re-run as is"), None);
        }
        db.answer_operator_question(&question.id, OperatorAnswer::MultipleChoice { value: action.into() })
            .unwrap();
        assert_eq!(task(&db, &original.id).blocked_reason.as_deref(), Some(EDITING_BRIEF));
        db.update_work_item(
            &original.id,
            WorkItemPatch::builder()
                .description("Use the service fixture to complete validation.")
                .build(),
        )
        .unwrap();
        let conn = db.connect().unwrap();
        let target: String = if bound {
            conn.query_row(
                "SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'",
                [&original.id],
                |r| r.get(0),
            )
            .unwrap()
        } else {
            original.id.clone()
        };
        let run = query_latest_execution_for_work_item(&conn, &target).unwrap().unwrap();
        assert_eq!(run.status, ExecutionStatus::Ready);
        assert_eq!(run.pr_url.as_deref(), bound.then_some(PR));
    }
}

#[test]
fn old_silent_rebrief_is_reported_as_a_fault_and_restores_the_decision() {
    let (_dir, db) = open_db();
    let (original, binding) = stopped(&db, true, true);
    db.set_metadata("stopped_work_continuation", "false").unwrap();
    repair(
        &db,
        &binding,
        GatekeeperResolution::ReBrief {
            description: "Use the service fixture.".into(),
        },
    );
    assert_no_card(&db, &original.id);
    assert!(queued(&db, &original.id).is_empty());
    assert_eq!(task(&db, &original.id).status, TaskStatus::Todo);
    db.set_metadata("stopped_work_continuation", "true").unwrap();
    let stranded = task(&db, &original.id);
    assert_eq!(
        crate::stuck_report::classification(&db.connect().unwrap(), &stranded, Some("run_ended")).unwrap(),
        "S24_missing_continuation"
    );
    assert_eq!(
        db.progression_clauses(&original.id)
            .unwrap()
            .unwrap()
            .stuck_kind
            .as_deref(),
        Some("S24_missing_continuation")
    );
    assert_eq!(db.reconcile_declared_incomplete_decisions(false).unwrap(), 1);
    let restored = task(&db, &original.id);
    assert_eq!(restored.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let question = restored.operator_question.unwrap();
    assert_eq!(question.run_summary.as_deref(), Some(BLOCKER));
    assert_eq!(
        question.answer_type.choice_disposition("Continue on PR"),
        Some(ChoiceDisposition::Resume)
    );
    assert!(queued(&db, &original.id).is_empty());
    assert_eq!(db.reconcile_declared_incomplete_decisions(false).unwrap(), 0);
}

#[test]
fn manual_restart_wording_agrees_with_start_admission_after_other_stops() {
    for status in [
        ExecutionStatus::Failed,
        ExecutionStatus::Cancelled,
        ExecutionStatus::Completed,
    ] {
        for bound in [false, true] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let item = work(&db, product.id, "Finish import");
            let exec = create_ready_chore_execution(&db, item.id.clone());
            db.start_execution_run(&exec.id, "worker", "session", "lease", "workspace", "/tmp/workspace")
                .unwrap();
            {
                let conn = db.connect().unwrap();
                conn.execute(
                    "UPDATE work_executions SET status = ?2 WHERE id = ?1",
                    params![exec.id, status.as_str()],
                )
                .unwrap();
                conn.execute(
                    "UPDATE tasks SET status = 'todo', autostart = 1, pr_url = ?2 WHERE id = ?1",
                    params![item.id, bound.then_some(PR)],
                )
                .unwrap();
            }
            let runtime = db.get_task_runtime(&item.id).unwrap();
            let result = db.request_execution_with_live_check(
                boss_protocol::RequestExecutionInput::builder()
                    .work_item_id(&item.id)
                    .explicit_start(true)
                    .build(),
                |_| false,
            );
            if bound {
                assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("pr_open"));
                assert!(result.unwrap_err().to_string().contains("bound PR"));
            } else {
                assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("run_ended"));
                assert_eq!(result.unwrap().status, ExecutionStatus::Ready);
            }
        }
    }
}
