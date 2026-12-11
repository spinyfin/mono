//! A fresh checkpoint must clear the warning on the subscribed board too.

use super::*;
use boss_engine_driver::ProgressFidelity;
use boss_engine_live_worker_state::HookOrigin;
use boss_engine_runtime::stale_worker_sweep::{SemanticStaleness, classify_semantic_staleness};

async fn next_worker(sink: &SessionSink) -> boss_protocol::LiveWorkerState {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
        .await
        .expect("fresh progress must publish the cleared hung warning")
        .expect("worker subscription closed");
    let states = match envelope.payload {
        FrontendEvent::WorkerLiveStatesList { states, .. } => states,
        FrontendEvent::WorkerLiveStatesDelta { update } => update.upserts,
        other => panic!("expected worker state, got {other:?}"),
    };
    assert_eq!(states.len(), 1);
    states.into_iter().next().unwrap()
}

/// Verifies that `event` clears a published hung warning without changing
/// visible activity or tool. `silent_tool_condition` describes the checkpoint
/// before the resume event (selecting the silent setup event and expected
/// pre-resume reaper verdict); `expected_tool_condition` pins the checkpoint's
/// `tool_condition` after `event` is applied.
async fn check_resumed_progress(
    event: WorkerEvent,
    silent_tool_condition: SemanticToolCondition,
    expected_tool_condition: SemanticToolCondition,
) {
    let (state, _dir) = test_server_state();
    let execution = spawned_worker(&state);
    state
        .live_worker_states
        .set_progress_fidelity(SLOT, ProgressFidelity::Rich);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old = now - 3 * 60 * 60;
    // Activity and current_tool stay identical across the resume, so only the
    // derived hung warning differs between the published snapshots.
    for event in [
        pre_tool_use(&execution).event,
        if silent_tool_condition == SemanticToolCondition::Yielded {
            WorkerEvent::ToolPoll {
                session_id: "codex-session".into(),
                awaiting_model: true,
            }
        } else {
            post_tool_use(&execution).event
        },
    ] {
        state.live_worker_states.apply_hook_event(
            SLOT,
            HookOrigin {
                ingress_seq: None,
                from_subagent: false,
                observed_at_ms: Some(old * 1000),
            },
            &event,
        );
    }
    let sink = make_session_sink();
    state.topic_broker.register_session("hung-board", sink.clone()).await;
    state
        .topic_broker
        .subscribe("hung-board", &[TOPIC_WORKER_LIVE_STATES.into()])
        .await;
    state.broadcast_live_worker_states().await;
    let silent = next_worker(&sink).await;
    assert_eq!(silent.activity, boss_protocol::WorkerActivity::Working);
    assert!(silent.hung_since.is_some(), "a silent open turn still warns");
    let checkpoint = state.live_worker_states.semantic_progress_for_slot(SLOT).unwrap();
    let reap = classify_semantic_staleness(
        checkpoint.tool_condition,
        Some(&checkpoint.progress_at),
        &checkpoint.progress_at,
        ProgressFidelity::Rich,
        now,
        2 * 60 * 60,
    );
    if silent_tool_condition == SemanticToolCondition::Yielded {
        assert_eq!(
            reap,
            SemanticStaleness::Healthy,
            "yielded commands are never auto-reaped"
        );
    } else {
        assert!(matches!(reap, SemanticStaleness::Stale { .. }));
    }

    dispatch_live_worker_state(&state, &hook(event, &execution)).await;
    let fresh = next_worker(&sink).await;
    assert!(fresh.hung_since.is_none());
    assert_eq!(fresh.activity, boss_protocol::WorkerActivity::Working);
    let checkpoint = state.live_worker_states.semantic_progress_for_slot(SLOT).unwrap();
    assert_eq!(
        state.work_db.get_run_semantic_progress_checkpoint(&execution).unwrap(),
        Some(checkpoint.clone())
    );
    assert_eq!(checkpoint.turn_condition, SemanticTurnCondition::InTurn);
    assert_eq!(checkpoint.tool_condition, expected_tool_condition);
    assert_eq!(
        classify_semantic_staleness(
            checkpoint.tool_condition,
            Some(&checkpoint.progress_at),
            &checkpoint.progress_at,
            ProgressFidelity::Rich,
            now,
            2 * 60 * 60,
        ),
        SemanticStaleness::Healthy,
    );
    // Healthy timestamp-only progress should still be deduplicated.
    dispatch_live_worker_state(
        &state,
        &hook(
            WorkerEvent::ModelProgress {
                session_id: "codex-session".into(),
            },
            &execution,
        ),
    )
    .await;
    assert!(
        tokio::time::timeout(
            crate::app::live_worker_broadcast::LIVE_WORKER_BROADCAST_INTERVAL + std::time::Duration::from_millis(50),
            sink.next(),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn long_tool_poll_publishes_recovery_without_a_tool_boundary() {
    check_resumed_progress(
        WorkerEvent::ToolPoll {
            session_id: "codex-session".into(),
            awaiting_model: false,
        },
        SemanticToolCondition::Yielded,
        SemanticToolCondition::InFlight,
    )
    .await;
}

#[tokio::test]
async fn fresh_yield_publishes_recovery_while_command_remains_running() {
    check_resumed_progress(
        WorkerEvent::ToolPoll {
            session_id: "codex-session".into(),
            awaiting_model: true,
        },
        SemanticToolCondition::Yielded,
        SemanticToolCondition::Yielded,
    )
    .await;
}

#[tokio::test]
async fn repeated_tool_completion_publishes_recovery_without_changing_activity() {
    check_resumed_progress(
        post_tool_use("unused").event,
        SemanticToolCondition::Idle,
        SemanticToolCondition::Idle,
    )
    .await;
}

#[tokio::test]
async fn model_output_publishes_recovery_without_changing_activity() {
    check_resumed_progress(
        WorkerEvent::ModelProgress {
            session_id: "codex-session".into(),
        },
        SemanticToolCondition::Idle,
        SemanticToolCondition::Idle,
    )
    .await;
}

#[tokio::test]
async fn recheck_rpc_keeps_a_silent_warning_and_clears_it_after_progress() {
    let (state, _dir) = test_server_state();
    let (execution, item) = spawned_worker_for_item(&state);
    // Production spawn binds the slot to its owner; attention reconciliation
    // needs that binding as well as the execution's registry entry.
    state.live_worker_states.register_spawn(
        SLOT,
        &execution,
        "claude-opus-4-7",
        4242,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: item.clone(),
            work_item_name: "worker recheck".into(),
            execution_id: execution.clone(),
        }),
    );
    state
        .live_worker_states
        .set_progress_fidelity(SLOT, ProgressFidelity::Rich);
    state.live_worker_states.seed_semantic_progress(
        SLOT,
        &boss_engine_live_worker_state::semantic_progress::SemanticProgressCheckpoint {
            progress_at: boss_engine_live_worker_state::iso8601_utc(1000),
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: SemanticTurnCondition::InTurn,
        },
    );
    for recovered in [false, true] {
        if recovered {
            // Recheck reads current driver evidence even before a broadcast.
            state
                .live_worker_states
                .apply_event(SLOT, &WorkerEvent::ModelProgress { session_id: "s".into() });
        }
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(Arc::new(state.work_db.query_connection().unwrap()))
            .sink(sink.clone())
            .session_id("recheck-test")
            .request_id("recheck")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        dispatch::dispatch_request(
            ctx,
            FrontendRequest::RecheckWorkerLiveness {
                run_id: execution.clone(),
            },
            false,
        )
        .await;
        let fresh = next_worker(&sink).await;
        assert_eq!(fresh.hung_since.is_none(), recovered);
        assert_eq!(fresh.activity, boss_protocol::WorkerActivity::Working);
        let open = state
            .work_db
            .list_open_attention_items_of_kind(boss_engine_storage_values::attention_kinds::HUNG_WORKER_ATTENTION_KIND)
            .unwrap();
        assert_eq!(
            open.iter()
                .any(|attention| attention.work_item_id.as_deref() == Some(&item)),
            !recovered
        );
        // The timer shares the recheck's transition history, so recovery does
        // not re-open the warning or require another tick to resolve it.
        assert!(!state.refresh_worker_liveness().await.unwrap());
    }
}

#[tokio::test]
async fn refresh_worker_liveness_recovers_from_poisoned_hung_mutex() {
    let (state, _dir) = test_server_state();
    let _execution = spawned_worker(&state);
    let poisoned_state = Arc::clone(&state);
    let _ = std::thread::spawn(move || {
        let mut guard = poisoned_state.hung_workers.lock().unwrap();
        guard.insert("stale-run".into(), ("stale-item".into(), None));
        panic!("simulate panic while holding hung_workers mutex");
    })
    .join();
    assert!(state.hung_workers.is_poisoned());

    state
        .refresh_worker_liveness()
        .await
        .expect("poisoned hung_workers mutex should recover without panicking");
    assert!(!state.hung_workers.is_poisoned());
    assert!(
        !state.hung_workers.lock().unwrap().contains_key("stale-run"),
        "poison recovery should clear stale snapshot entries before reconciling"
    );
}

#[tokio::test]
async fn liveness_pass_still_sweeps_declared_waits_when_hung_refresh_fails() {
    let (state, _dir) = test_server_state();
    let execution = spawned_worker(&state);
    state.live_worker_states.apply_event(
        SLOT,
        &WorkerEvent::Stop {
            session_id: "s".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::AwaitingInput,
        },
    );
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .wait_registry
        .declare(&execution, "build".into(), None, 60, now - 120)
        .unwrap();

    let hung_err: Result<bool, tokio::task::JoinError> =
        tokio::task::spawn_blocking(|| -> bool { panic!("simulated hung refresh failure") }).await;
    assert!(hung_err.is_err());

    let result = state.sweep_waits_and_combine_liveness(hung_err).await;
    assert!(result.is_err());
    let live = state.live_worker_states.get(SLOT).unwrap();
    assert_eq!(live.activity, boss_protocol::WorkerActivity::WaitOverdue);
}
