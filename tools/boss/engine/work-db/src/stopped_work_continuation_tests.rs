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

#[test]
fn legacy_pr_restart_queues_a_revision_or_retains_the_question() {
    for state in [PrOpenState::Open, PrOpenState::ClosedUnmerged] {
        let (_dir, db) = open_db();
        let db = db.with_pr_state_checker(Arc::new(crate::pr_state::StaticPrStateChecker(state.clone())));
        db.set_metadata("stopped_work_continuation", "false").unwrap();
        let (original, _) = stopped(&db, true, false);
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        let question = task(&db, &original.id).operator_question.unwrap();
        assert_eq!(
            question.answer_type.choice_disposition("Re-run as is"),
            Some(ChoiceDisposition::Restart)
        );
        db.set_metadata("stopped_work_continuation", "true").unwrap();
        let result = db.answer_operator_question_with(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: "Re-run as is".into(),
            },
            &crate::pr_state::StaticPrStateChecker(state.clone()),
        );
        if state == PrOpenState::Open {
            assert!(result.unwrap().minted_execution);
            assert_no_card(&db, &original.id);
            let conn = db.connect().unwrap();
            let revision: String = conn
                .query_row(
                    "SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'",
                    [&original.id],
                    |r| r.get(0),
                )
                .unwrap();
            drop(conn);
            assert!(!queued(&db, &revision).is_empty());
        } else {
            assert!(result.unwrap_err().to_string().contains("closed"));
            assert!(task(&db, &original.id).operator_question.is_some());
        }
    }
}

#[test]
fn owner_closed_pr_continuation_saves_the_brief_and_explains_the_hold() {
    for state in [PrOpenState::ClosedUnmerged, PrOpenState::Merged] {
        let (_dir, db) = open_db();
        let db = db.with_pr_state_checker(Arc::new(crate::pr_state::StaticPrStateChecker(state.clone())));
        let (original, _) = stopped(&db, true, false);
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
        let question = task(&db, &original.id).operator_question.unwrap();
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: "Continue on PR".into(),
            },
        )
        .unwrap();
        let brief = "Use the existing service fixture to finish validation.";
        db.update_work_item(&original.id, WorkItemPatch::builder().description(brief).build())
            .unwrap();
        let retained = task(&db, &original.id);
        assert_eq!(retained.description, brief);
        let question = retained.operator_question.unwrap();
        assert!(question.explanation.contains("Continuation is unavailable"));
        assert_eq!(question.answer_type.choice_disposition("Continue on PR"), None);
        assert_eq!(
            question.answer_type.choice_disposition("Park"),
            Some(ChoiceDisposition::Park)
        );
    }
}

struct FailingPrStateChecker;

impl crate::pr_state::PrStateChecker for FailingPrStateChecker {
    fn check(&self, _pr_url: &str) -> Result<PrOpenState> {
        anyhow::bail!("github unreachable")
    }
}

#[test]
fn a_failed_owner_retry_keeps_the_card_layout_and_reports_the_error_once() {
    let (_dir, db) = open_db();
    let db = db.with_pr_state_checker(Arc::new(FailingPrStateChecker));
    let (original, _) = stopped(&db, true, false);
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    for (attempt, brief) in ["First edited brief.", "Second edited brief."].into_iter().enumerate() {
        let question = task(&db, &original.id).operator_question.unwrap();
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: "Continue on PR".into(),
            },
        )
        .unwrap();
        db.update_work_item(&original.id, WorkItemPatch::builder().description(brief).build())
            .unwrap();
        let retained = task(&db, &original.id);
        assert_eq!(retained.description, brief, "attempt {attempt}");
        let question = retained.operator_question.unwrap();
        assert_eq!(
            question.answer_type.choice_disposition("Continue on PR"),
            Some(ChoiceDisposition::Resume)
        );
        assert!(
            question.explanation.starts_with("Context:\n"),
            "{}",
            question.explanation
        );
        assert_eq!(question.explanation.matches("github unreachable").count(), 1);
    }
}

#[test]
fn missing_continuation_excludes_owner_holds_and_remintable_attempts() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = work(&db, product.id, "Finish import");
    let execution = create_ready_chore_execution(&db, item.id.clone());
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'todo', autostart = 1, blocked_reason = NULL WHERE id = ?1",
        [&item.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'cancelled' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    drop(conn);
    let missing = || {
        let conn = db.connect().unwrap();
        conn.query_row(
            &format!(
                "SELECT {} FROM tasks t WHERE id = ?1",
                crate::stopped_work_continuation::missing_continuation_sql("t")
            ),
            [&item.id],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
    };
    assert!(missing());
    assert_eq!(
        {
            let conn = db.connect().unwrap();
            let task = query_task(&conn, &item.id).unwrap().unwrap();
            crate::stuck_report::classification(&conn, &task, Some("dispatch_paused")).unwrap()
        },
        "S23_global_hold:dispatch_paused"
    );
    for (kind, expected, progression) in [
        (
            boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_ENTRY_CANCELLED_ATTENTION_KIND,
            "S17_merge_queue",
            None,
        ),
        (
            "abandoned_branch_no_pr",
            "S22_abandoned_branch",
            Some("S22_abandoned_branch"),
        ),
        (
            "worker_recovery_exhausted",
            "S14_worker_recovery",
            Some("S14_worker_recovery"),
        ),
    ] {
        db.create_attention_item(
            CreateAttentionItemInput::builder()
                .work_item_id(&item.id)
                .kind(kind)
                .title("Specific continuation hold")
                .body_markdown("Waiting for recovery.")
                .build(),
        )
        .unwrap();
        assert_eq!(
            {
                let conn = db.connect().unwrap();
                let task = query_task(&conn, &item.id).unwrap().unwrap();
                crate::stuck_report::classification(&conn, &task, Some("run_ended")).unwrap()
            },
            expected
        );
        assert_eq!(
            db.progression_clauses(&item.id).unwrap().unwrap().stuck_kind.as_deref(),
            progression
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_attention_items SET status = 'resolved' WHERE work_item_id = ?1",
                [&item.id],
            )
            .unwrap();
    }
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '100' WHERE id = ?1", [&item.id])
        .unwrap();
    assert!(!missing());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET parked_at = NULL, human_driven = 1 WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
    assert!(!missing());
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET human_driven = 0 WHERE id = ?1", [&item.id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned', started_at = NULL WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    assert!(!missing());
}

#[test]
fn missing_continuation_age_starts_after_the_execution_ends() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item = work(&db, product.id, "Finish import");
    let execution = create_ready_chore_execution(&db, item.id.clone());
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'todo', autostart = 1, blocked_reason = NULL, updated_at = '100' WHERE id = ?1",
        [&item.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'cancelled', created_at = '100', finished_at = '10000' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    drop(conn);
    let conn = db.connect().unwrap();
    conn.execute("DELETE FROM task_status_audit WHERE work_item_id = ?1", [&item.id])
        .unwrap();
    conn.execute(
        "INSERT INTO task_status_audit (work_item_id, property, old_value, new_value, actor, changed_at, basis)
        VALUES (?1, 'status', 'todo', 'todo', 'engine', '100', 'test'),
               (?1, 'autostart', '0', '1', 'engine', '100', 'test')",
        [&item.id],
    )
    .unwrap();
    drop(conn);
    let clauses = db.progression_clauses(&item.id).unwrap().unwrap();
    assert_eq!(clauses.stuck_kind.as_deref(), Some("S24_missing_continuation"));
    assert!(clauses.stuck_since >= 10000, "{clauses:?}");
}

#[test]
fn revision_explanation_belongs_to_the_execution_being_continued() {
    let (_dir, db) = open_db();
    let db = db.with_pr_state_checker(Arc::new(crate::pr_state::StaticPrStateChecker(PrOpenState::Open)));
    let (original, _) = stopped(&db, true, false);
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
        VALUES ('earlier-attempt', ?1, 'chore_implementation', 'failed', 'https://github.com/example/repo', '1')",
        [&original.id],
    )
    .unwrap();
    conn.execute("INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
        VALUES ('earlier-stop', 'earlier-attempt', ?1, 'run_done', ?2, 'earlier-stop', 'applied', '9999999999')",
        params![original.id, r#"{"outcome":"blocked","summary":"Unrelated earlier stop"}"#]).unwrap();
    drop(conn);
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    let question = task(&db, &original.id).operator_question.unwrap();
    db.answer_operator_question(
        &question.id,
        OperatorAnswer::MultipleChoice {
            value: "Continue on PR".into(),
        },
    )
    .unwrap();
    db.update_work_item(
        &original.id,
        WorkItemPatch::builder()
            .description("Use the fixture and finish validation.")
            .build(),
    )
    .unwrap();
    let conn = db.connect().unwrap();
    let revision: String = conn
        .query_row(
            "SELECT description FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'",
            [&original.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(revision.contains(BLOCKER.trim_end()));
    assert!(!revision.contains("Unrelated earlier stop"));
}

#[test]
fn parked_owner_pr_continuation_retains_saved_instructions() {
    let (_dir, db) = open_db();
    let (original, _) = stopped(&db, true, false);
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    let question = task(&db, &original.id).operator_question.unwrap();
    db.answer_operator_question(
        &question.id,
        OperatorAnswer::MultipleChoice {
            value: "Continue on PR".into(),
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '100' WHERE id = ?1", [&original.id])
        .unwrap();
    db.update_work_item(
        &original.id,
        WorkItemPatch::builder()
            .description("Use the fixture after the hold is lifted.")
            .build(),
    )
    .unwrap();
    let retained = task(&db, &original.id);
    assert_eq!(retained.description, "Use the fixture after the hold is lifted.");
    assert!(retained.operator_question.unwrap().explanation.contains("parked"));
    assert!(queued(&db, &original.id).is_empty());
}

#[test]
fn legacy_ordinary_restart_keeps_the_question_when_admission_cannot_queue() {
    let (_dir, db) = open_db();
    let (original, _) = stopped(&db, false, false);
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    let question = task(&db, &original.id).operator_question.unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET repo_remote_url = NULL WHERE id = ?1",
            [&original.product_id],
        )
        .unwrap();
    let error = db
        .answer_operator_question(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: "Re-run as is".into(),
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("could not be queued"), "{error:#}");
    assert!(task(&db, &original.id).operator_question.is_some());
    assert!(queued(&db, &original.id).is_empty());
}
