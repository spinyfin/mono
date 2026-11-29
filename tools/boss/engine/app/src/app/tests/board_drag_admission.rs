use super::*;

#[tokio::test]
async fn cleanup_failure_keeps_the_original_hard_cap_refusal() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    fill_pool_to_its_hard_cap(&state).await;
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_cancel BEFORE UPDATE OF status ON work_executions
         WHEN NEW.status = 'cancelled' BEGIN SELECT RAISE(ABORT, 'cleanup unavailable'); END;",
        )
        .unwrap();
    let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
    assert!(message.contains("worker slots are in use"), "{message}");
    assert!(!message.contains("cleanup unavailable"), "{message}");
}

#[tokio::test]
async fn cleanup_failure_keeps_the_original_launch_intent_error() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_intent BEFORE UPDATE OF explicitly_launched ON tasks
         BEGIN SELECT RAISE(ABORT, 'intent unavailable'); END;
         CREATE TRIGGER refuse_release BEFORE UPDATE OF status ON work_executions
         WHEN OLD.status = 'claimed' AND NEW.status = 'ready'
         BEGIN SELECT RAISE(ABORT, 'release unavailable'); END;",
        )
        .unwrap();
    let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
    assert!(message.contains("intent unavailable"), "{message}");
    assert!(!message.contains("release unavailable"), "{message}");
    assert_eq!(state.execution_coordinator.worker_pool().occupancy().await.working, 0);
}

#[tokio::test]
async fn board_launch_waits_for_a_repository_permit_after_accepting_the_move() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    let limiter = state.execution_coordinator.repo_lease_limiter();
    let repo = "git@example.com:drag/launch.git";
    let first = limiter.try_begin(repo, "first-lease").unwrap();
    let second = limiter.try_begin(repo, "second-lease").unwrap();
    assert_moved_to_active(drop_on_doing(&state, &seeded.task.id).await);
    let execution = dispatched_by_the_move(&state, &seeded.task.id);
    assert_eq!(
        state.work_db.get_execution(&execution).unwrap().status,
        ExecutionStatus::Claimed
    );
    assert!(launch_recorded(&state, &seeded, &seeded.task.id));
    drop(first);
    wait_until_started(&state, &execution).await;
    drop(second);
}

#[tokio::test]
async fn board_launch_waits_for_startup_preflight_after_accepting_the_move() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    state.execution_coordinator.set_local_capability_discovery_pending(true);
    assert_moved_to_active(drop_on_doing(&state, &seeded.task.id).await);
    let execution = dispatched_by_the_move(&state, &seeded.task.id);
    assert_eq!(
        state.work_db.get_execution(&execution).unwrap().status,
        ExecutionStatus::Claimed
    );
    state
        .execution_coordinator
        .set_local_capability_discovery_pending(false);
    wait_until_started(&state, &execution).await;
}

#[tokio::test]
async fn confirmed_board_launch_bypasses_focus_and_interactive_cap() {
    for pause_lifted in [false, true] {
        let (state, _dir) = test_server_state_with_fakes();
        let seeded = seed(&state);
        focus_on(&state, &seeded.other_project_id);
        state
            .execution_coordinator
            .worker_pool()
            .claim_working("occupied", None)
            .await
            .unwrap();
        state
            .execution_coordinator
            .set_max_concurrent_interactive_workers(1)
            .unwrap();
        if !pause_lifted {
            state.execution_coordinator.pause_dispatch(
                123,
                DispatchPauseOrigin::Operator,
                PauseReason::new("inspection").unwrap(),
            );
        }
        let preview = state
            .execution_coordinator
            .evaluate_board_dispatch_admission(&seeded.task.id)
            .await
            .unwrap();
        assert!(
            !preview
                .blockers
                .iter()
                .any(|b| matches!(b.code.as_str(), "focus_mode" | "interactive_concurrency_cap"))
        );
        let sink = make_session_sink();
        handle_move_work_item_on_board(
            dispatch(&state, &sink),
            FrontendRequest::MoveWorkItemOnBoard {
                id: seeded.task.id.clone(),
                target: BoardDropTarget::new(BoardColumn::Doing, None),
                bypass_dispatch_pause: true,
                observed_pause_since_epoch_s: Some(123),
                explicit_status: None,
            },
        )
        .await;
        sink.close();
        assert_moved_to_active(sink.next().await.unwrap().payload);
        assert!(launch_recorded(&state, &seeded, &seeded.task.id));
        let execution = dispatched_by_the_move(&state, &seeded.task.id);
        wait_until_started(&state, &execution).await;
    }
}

#[tokio::test]
async fn board_launch_applies_start_effects_only_after_admission() {
    for refused in [true, false] {
        let (state, _dir) = test_server_state_with_fakes();
        let mut seeded = seed(&state);
        let conn = state.work_db.connect().unwrap();
        conn.execute(
        "UPDATE tasks SET deferred = 1, dispatch_failed_reason = 'churn_guard', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        [&seeded.task.id],
    )
    .unwrap();
        let question = serde_json::json!({"text": "Retry?", "answer_type": {"kind": "yes_no"}, "explanation": "Choose whether to retry."});
        conn.execute("INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at) VALUES ('question', ?1, ?2, 'proposal', ?3, 'open', '2026-01-01')", rusqlite::params![seeded.task.id, seeded.prior[0], question.to_string()]).unwrap();
        drop(conn);
        seeded.task = current_task(&state, &seeded.task.id);
        if refused {
            fill_pool_to_its_hard_cap(&state).await;
            let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
            assert!(message.contains("worker slots are in use"), "{message}");
            assert_nothing_left_behind(&state, &seeded);
        } else {
            assert_moved_to_active(drop_on_doing(&state, &seeded.task.id).await);
            let task = current_task(&state, &seeded.task.id);
            assert!(!task.deferred);
            assert!(task.dispatch_failed_reason.is_none());
            wait_until_started(&state, &dispatched_by_the_move(&state, &seeded.task.id)).await;
        }
        let conn = state.work_db.connect().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM operator_questions WHERE id = 'question'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, if refused { "open" } else { "withdrawn" });
    }
}
