use super::*;
use boss_engine_runtime::test_support::request_manual_execution;

/// A full pool queues the start. If the queued start cannot be recorded
/// either, and neither can the cleanup, the owner is still told the real
/// reason nothing started: the pool is full.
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
            "CREATE TRIGGER refuse_intent BEFORE UPDATE OF explicitly_launched ON tasks
         BEGIN SELECT RAISE(ABORT, 'intent unavailable'); END;
         CREATE TRIGGER refuse_cancel BEFORE UPDATE OF status ON work_executions
         WHEN NEW.status = 'cancelled' BEGIN SELECT RAISE(ABORT, 'cleanup unavailable'); END;",
        )
        .unwrap();
    let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
    assert!(message.contains("worker slots are in use"), "{message}");
    assert!(!message.contains("cleanup unavailable"), "{message}");
    assert!(!message.contains("intent unavailable"), "{message}");
}

/// A start that can be neither run nor queued is refused and cleaned up the
/// way any other refusal is: nothing is left to start later.
#[tokio::test]
async fn a_full_pool_start_that_cannot_be_queued_is_refused_and_rolled_back() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    fill_pool_to_its_hard_cap(&state).await;
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_intent BEFORE UPDATE OF explicitly_launched ON tasks
         BEGIN SELECT RAISE(ABORT, 'intent unavailable'); END;",
        )
        .unwrap();
    let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
    assert!(message.contains("worker slots are in use"), "{message}");
    assert_nothing_left_behind(&state, &seeded);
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
async fn claimed_status_lookup_error_recovers_instead_of_treating_the_row_as_cancelled() {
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
        .fail_next_claimed_status_lookup_for_test("injected claimed-status lookup failure");
    for _ in 0..100 {
        if state.work_db.get_execution(&execution).unwrap().status != ExecutionStatus::Claimed {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_ne!(
        state.work_db.get_execution(&execution).unwrap().status,
        ExecutionStatus::Claimed,
        "a lookup error must recover the durable claim instead of disarming it as cancellation"
    );
    for _ in 0..100 {
        if state.execution_coordinator.worker_pool().claims().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        state.execution_coordinator.worker_pool().claims().await.is_empty(),
        "worker slot must be released after a claimed-status lookup error"
    );
    let started = boss_dispatch_reader::read_current(&state.dispatch_event_root)
        .expect("read dispatch events")
        .events
        .into_iter()
        .any(|event| event.stage == "run_started" && event.execution_id == execution);
    assert!(!started, "a lookup error must not start the worker");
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

/// The owner's start lifts what was holding the item — a deferral and the
/// churn-guard stop — both when a slot is free and when the start has to
/// queue for one. A churn-guarded item the owner restarts is therefore not
/// held by the guard again once a slot frees. An open question is different:
/// it must be answered before a Doing drop.
#[tokio::test]
async fn board_launch_applies_start_effects_whether_it_starts_now_or_queues() {
    for full in [true, false] {
        let (state, _dir) = test_server_state_with_fakes();
        let mut seeded = seed(&state);
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET deferred = 1, dispatch_failed_reason = 'churn_guard' WHERE id = ?1",
            [&seeded.task.id],
        )
        .unwrap();
        drop(conn);
        seeded.task = current_task(&state, &seeded.task.id);
        if full {
            fill_pool_to_its_hard_cap(&state).await;
        }
        assert_moved_to_active(drop_on_doing(&state, &seeded.task.id).await);
        let task = current_task(&state, &seeded.task.id);
        assert!(!task.deferred);
        assert!(
            task.dispatch_failed_reason.is_none(),
            "the owner's start lifts the churn-guard stop whether it runs now or queues"
        );
        let execution = dispatched_by_the_move(&state, &seeded.task.id);
        if full {
            assert_eq!(queued_by_the_move(&state, &seeded).await.id, execution);
            free_one_slot(&state, 0).await;
        }
        wait_until_started(&state, &execution).await;
    }
}

#[tokio::test]
async fn board_launch_refuses_persistent_runtime_preflight_failure_without_mutating_state() {
    let (state, _dir) = test_server_state_with_fakes();
    let mut seeded = seed(&state);
    let conn = state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET deferred = 1, dispatch_failed_reason = 'churn_guard' WHERE id = ?1",
        [&seeded.task.id],
    )
    .unwrap();
    drop(conn);
    seeded.task = current_task(&state, &seeded.task.id);

    state
        .execution_coordinator
        .set_dispatch_preflight_block(Some("tmux binary not found".to_owned()));

    let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
    assert!(message.contains("tmux binary not found"), "{message}");
    assert_nothing_left_behind(&state, &seeded);
    assert_eq!(state.execution_coordinator.worker_pool().occupancy().await.working, 0);
    assert!(
        !state
            .execution_coordinator
            .inflight_dispatches()
            .is_work_item_dispatching(&seeded.task.id)
    );
}

/// An open owner question keeps the card in Review ▸ Needs Attention. A
/// Doing or Backlog drop is refused before any launch/preflight work, and
/// the question stays open for the owner to answer.
#[tokio::test]
async fn board_launch_refuses_open_question_moves_without_mutating_state() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    let conn = state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        [&seeded.task.id],
    )
    .unwrap();
    let question = serde_json::json!({
        "text": "Retry?",
        "answer_type": {"kind": "yes_no"},
        "explanation": "Choose whether to retry."
    });
    conn.execute(
        "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at) VALUES ('question', ?1, ?2, 'proposal', ?3, 'open', '2026-01-01')",
        rusqlite::params![seeded.task.id, seeded.prior[0], question.to_string()],
    )
    .unwrap();
    drop(conn);

    for column in [BoardColumn::Doing, BoardColumn::Backlog] {
        let sink = make_session_sink();
        handle_move_work_item_on_board(
            dispatch(&state, &sink),
            FrontendRequest::MoveWorkItemOnBoard {
                id: seeded.task.id.clone(),
                target: BoardDropTarget::new(column, None),
                bypass_dispatch_pause: false,
                observed_pause_since_epoch_s: None,
                explicit_status: None,
            },
        )
        .await;
        sink.close();
        match sink.next().await.expect("handler must respond").payload {
            FrontendEvent::WorkItemRefused { code, message, .. } => {
                assert_eq!(code, BoardRefusalCode::DropRefused);
                assert!(message.contains("open question"), "{message}");
            }
            other => panic!("expected the question move to be refused, got {other:?}"),
        }
    }

    let task = current_task(&state, &seeded.task.id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let conn = state.work_db.connect().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM operator_questions WHERE id = 'question'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "open");
}

#[tokio::test]
async fn refusal_restores_stale_ci_remediation_execution_metadata() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    let ci_exec = state
        .work_db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(seeded.task.id.clone())
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .expect("create ci_remediation execution");
    state
        .work_db
        .start_execution_run(&ci_exec.id, "worker-9", "repo-1", "lease-ci", "ws-ci", "/tmp/ws-ci")
        .expect("start ci_remediation run");
    // Move task back to blocked so the board drop is a transition to Doing;
    // no worker is registered in live_worker_states, so ci_exec is stale.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure' WHERE id = ?1",
            [&seeded.task.id],
        )
        .unwrap();

    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_intent BEFORE UPDATE OF explicitly_launched ON tasks
         BEGIN SELECT RAISE(ABORT, 'intent unavailable'); END;",
        )
        .unwrap();
    let message = assert_refused(drop_on_doing(&state, &seeded.task.id).await, &seeded.task.id);
    assert!(message.contains("intent unavailable"), "{message}");

    let after = state.work_db.get_execution(&ci_exec.id).expect("read ci_remediation");
    assert_eq!(after.status, ExecutionStatus::Running);
    assert_eq!(after.cube_lease_id.as_deref(), Some("lease-ci"));
    assert_eq!(after.cube_workspace_id.as_deref(), Some("ws-ci"));
    assert_eq!(after.workspace_path.as_deref(), Some("/tmp/ws-ci"));
    assert_eq!(after.preferred_workspace_id, None);

    let all = executions(&state, &seeded.task.id);
    assert!(
        all.iter()
            .all(|e| !matches!(e.status, ExecutionStatus::Ready | ExecutionStatus::Claimed)),
        "refused board drop must leave no ready or claimed execution behind: {all:?}"
    );
}

#[tokio::test]
async fn refusal_keeps_single_claim_owner_so_concurrent_drain_cannot_steal_or_lose_claim() {
    let (state, _dir) = test_server_state_with_fakes();
    let seeded = seed(&state);
    let input = boss_protocol::RequestExecutionInput::builder()
        .work_item_id(seeded.task.id.clone())
        .explicit_start(true)
        .build();
    let prepared = state
        .work_db
        .prepare_board_execution(input.clone(), |_| false)
        .expect("prepare board execution");
    assert!(prepared.claimed);
    let exec_id = prepared.execution.id.clone();

    // Inner refusal (pool at hard cap) must NOT release `claimed -> ready`.
    fill_pool_to_its_hard_cap(&state).await;
    let err = state
        .execution_coordinator
        .force_dispatch_at_claim_for_test(
            &exec_id,
            input,
            boss_engine_dispatch::coordinator::DispatchAdmission::Queued,
        )
        .await
        .expect_err("hard cap must refuse admission");
    assert!(
        err.to_string().contains("hard cap") || err.to_string().contains("slots"),
        "{err:#}"
    );
    assert_eq!(
        state.work_db.get_execution(&exec_id).unwrap().status,
        ExecutionStatus::Claimed,
        "inner refusal must keep the durable claim until outer rollback runs"
    );

    // A concurrent drain between inner refusal and outer rollback cannot claim it.
    let _ = state.execution_coordinator.drain_ready_queue_for_test().await;
    assert_eq!(
        state.work_db.get_execution(&exec_id).unwrap().status,
        ExecutionStatus::Claimed,
    );

    // Outer rollback cancels the newly prepared row directly from `claimed`.
    let rolled_back = state
        .work_db
        .rollback_board_execution(&exec_id, prepared.rollback.unwrap(), "refused")
        .expect("rollback board execution");
    assert!(rolled_back);
    assert_eq!(
        state.work_db.get_execution(&exec_id).unwrap().status,
        ExecutionStatus::Cancelled,
    );

    // If a concurrent drain already owns a `Claimed` row for another ready
    // execution, rollback on a non-claimed row is a no-op and never touches it.
    let drain_owned = request_manual_execution(&state.work_db, seeded.task.id.clone());
    state
        .work_db
        .claim_execution_for_dispatch(&drain_owned.id)
        .expect("drain claims execution");
    let second_prepared = state
        .work_db
        .prepare_board_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(seeded.task.id.clone())
                .explicit_start(true)
                .build(),
            |_| true,
        )
        .expect("prepare sees already-claimed row");
    assert!(!second_prepared.claimed);
    assert!(second_prepared.rollback.is_none());
    assert_eq!(
        state.work_db.get_execution(&drain_owned.id).unwrap().status,
        ExecutionStatus::Claimed,
        "concurrent drain's claim must remain untouched"
    );
}

#[tokio::test]
async fn cancelled_board_launch_aborts_cleanly_while_waiting_on_repo_permit() {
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
    assert_eq!(state.execution_coordinator.worker_pool().claims().await.len(), 1);

    // The waiting launch records the workspace-wait reason on the row while parked.
    let expected_wait = boss_engine_storage_values::dispatch_wait::WAITING_FOR_WORKSPACE_REASON;
    for _ in 0..100 {
        if state
            .work_db
            .get_execution(&execution)
            .unwrap()
            .dispatch_wait_reason
            .as_deref()
            == Some(expected_wait)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        state
            .work_db
            .get_execution(&execution)
            .unwrap()
            .dispatch_wait_reason
            .as_deref(),
        Some(expected_wait),
        "board launch waiting on repo permit must record workspace-wait reason"
    );

    // Cancel the claimed execution while both repo permits are still held.
    state
        .work_db
        .cancel_execution_with(
            &execution,
            boss_work_db::CancelExecutionOpts {
                reason: Some("card dragged back to Backlog".to_owned()),
                queued_only: true,
                record_failure_reason: false,
            },
        )
        .expect("cancel waiting claimed execution");
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&seeded.task.id])
        .unwrap();

    // Without releasing any repo permit, the waiting task must observe
    // cancellation and release its worker slot and in-flight reservation.
    for _ in 0..100 {
        if state.execution_coordinator.worker_pool().claims().await.is_empty()
            && !state
                .execution_coordinator
                .inflight_dispatches()
                .is_work_item_dispatching(&seeded.task.id)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    assert!(
        state.execution_coordinator.worker_pool().claims().await.is_empty(),
        "worker slot must be released before any repo permit frees"
    );
    assert_eq!(
        state.work_db.get_execution(&execution).unwrap().status,
        ExecutionStatus::Cancelled,
        "cancelled execution must not start"
    );
    assert!(
        !state
            .execution_coordinator
            .inflight_dispatches()
            .is_work_item_dispatching(&seeded.task.id),
        "in-flight reservation must be released before any repo permit frees"
    );

    // A new drag of the same card is accepted while both permits are still held.
    assert_moved_to_active(drop_on_doing(&state, &seeded.task.id).await);
    let replacement = dispatched_by_the_move(&state, &seeded.task.id);
    assert_ne!(replacement, execution);
    assert_eq!(
        state.work_db.get_execution(&replacement).unwrap().status,
        ExecutionStatus::Claimed
    );

    // Release one permit so the replacement launch proceeds to start.
    drop(first);
    wait_until_started(&state, &replacement).await;

    let started = boss_dispatch_reader::read_current(&state.dispatch_event_root)
        .expect("read dispatch events")
        .events
        .into_iter()
        .any(|event| event.stage == "run_started" && event.execution_id == execution);
    assert!(!started, "cancelled waiting execution must never emit run_started");
    drop(second);
}

#[tokio::test]
async fn confirmed_board_override_emits_audit_events_on_refusal_and_acceptance() {
    // 1. Stale generation refusal emits dispatch_pause_override_refused.
    {
        let (state, _dir) = test_server_state_with_fakes();
        let seeded = seed(&state);
        state.execution_coordinator.pause_dispatch(
            123,
            DispatchPauseOrigin::Operator,
            PauseReason::new("inspection").unwrap(),
        );
        let sink = make_session_sink();
        handle_move_work_item_on_board(
            dispatch(&state, &sink),
            FrontendRequest::MoveWorkItemOnBoard {
                id: seeded.task.id.clone(),
                target: BoardDropTarget::new(BoardColumn::Doing, None),
                bypass_dispatch_pause: true,
                observed_pause_since_epoch_s: Some(999),
                explicit_status: None,
            },
        )
        .await;
        sink.close();
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkItemRefused {
                id,
                code: BoardRefusalCode::PauseOverrideRefused,
                ..
            } => assert_eq!(id, seeded.task.id),
            other => panic!("expected PauseOverrideRefused, got {other:?}"),
        }

        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .expect("read dispatch events")
            .events;
        let refused = events
            .iter()
            .find(|e| {
                e.stage == "dispatch_pause_override_refused" && e.work_item_id.as_deref() == Some(&seeded.task.id)
            })
            .expect("stale generation must emit dispatch_pause_override_refused");
        assert_eq!(refused.details["entry_point"], "app_drag");
        assert_eq!(refused.details["pause_origin"], "operator");
        assert_eq!(refused.details["pause_reason"], "inspection");
        assert_eq!(refused.details["paused_since_epoch_s"], 123);
        assert!(
            refused.details["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "refused event must carry a reason: {:?}",
            refused.details
        );
        assert!(
            !events.iter().any(|e| e.stage == "dispatch_pause_override"),
            "refused override must not emit dispatch_pause_override"
        );
    }

    // 2. Hard-cap refusal emits dispatch_pause_override_refused.
    {
        let (state, _dir) = test_server_state_with_fakes();
        let seeded = seed(&state);
        fill_pool_to_its_hard_cap(&state).await;
        state.execution_coordinator.pause_dispatch(
            456,
            DispatchPauseOrigin::Operator,
            PauseReason::new("maintenance").unwrap(),
        );
        let sink = make_session_sink();
        handle_move_work_item_on_board(
            dispatch(&state, &sink),
            FrontendRequest::MoveWorkItemOnBoard {
                id: seeded.task.id.clone(),
                target: BoardDropTarget::new(BoardColumn::Doing, None),
                bypass_dispatch_pause: true,
                observed_pause_since_epoch_s: Some(456),
                explicit_status: None,
            },
        )
        .await;
        sink.close();
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkItemRefused {
                id,
                code: BoardRefusalCode::PauseOverrideRefused,
                ..
            } => assert_eq!(id, seeded.task.id),
            other => panic!("expected PauseOverrideRefused, got {other:?}"),
        }

        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .expect("read dispatch events")
            .events;
        let refused = events
            .iter()
            .find(|e| {
                e.stage == "dispatch_pause_override_refused" && e.work_item_id.as_deref() == Some(&seeded.task.id)
            })
            .expect("hard cap refusal must emit dispatch_pause_override_refused");
        assert_eq!(refused.details["entry_point"], "app_drag");
        assert_eq!(refused.details["pause_origin"], "operator");
        assert_eq!(refused.details["pause_reason"], "maintenance");
        assert_eq!(refused.details["paused_since_epoch_s"], 456);
        assert!(
            refused.details["reason"]
                .as_str()
                .is_some_and(|r| r.contains("hard cap") || r.contains("slots")),
            "refused event must carry hard-cap reason: {:?}",
            refused.details
        );
        assert!(
            !events.iter().any(|e| e.stage == "dispatch_pause_override"),
            "hard-cap refused override must not emit dispatch_pause_override"
        );
    }

    // 3. Accepted override emits dispatch_pause_override with origin, reason, and timestamp.
    {
        let (state, _dir) = test_server_state_with_fakes();
        let seeded = seed(&state);
        state.execution_coordinator.pause_dispatch(
            789,
            DispatchPauseOrigin::Operator,
            PauseReason::new("release window").unwrap(),
        );
        let sink = make_session_sink();
        handle_move_work_item_on_board(
            dispatch(&state, &sink),
            FrontendRequest::MoveWorkItemOnBoard {
                id: seeded.task.id.clone(),
                target: BoardDropTarget::new(BoardColumn::Doing, None),
                bypass_dispatch_pause: true,
                observed_pause_since_epoch_s: Some(789),
                explicit_status: None,
            },
        )
        .await;
        sink.close();
        assert_moved_to_active(sink.next().await.unwrap().payload);
        let execution = dispatched_by_the_move(&state, &seeded.task.id);
        wait_until_started(&state, &execution).await;

        let events = boss_dispatch_reader::read_current(&state.dispatch_event_root)
            .expect("read dispatch events")
            .events;
        let accepted = events
            .iter()
            .find(|e| e.stage == "dispatch_pause_override" && e.execution_id == execution)
            .expect("accepted confirmed drag must emit dispatch_pause_override");
        assert_eq!(accepted.work_item_id.as_deref(), Some(seeded.task.id.as_str()));
        assert_eq!(accepted.details["entry_point"], "app_drag");
        assert_eq!(accepted.details["pause_origin"], "operator");
        assert_eq!(accepted.details["pause_reason"], "release window");
        assert_eq!(accepted.details["paused_since_epoch_s"], 789);
        assert!(
            !events.iter().any(|e| e.stage == "dispatch_pause_override_refused"),
            "accepted override must not emit dispatch_pause_override_refused"
        );
    }
}
