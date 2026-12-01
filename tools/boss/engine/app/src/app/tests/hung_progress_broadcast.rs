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
    let FrontendEvent::WorkerLiveStatesList { states, .. } = envelope.payload else {
        panic!("expected a worker snapshot");
    };
    assert_eq!(states.len(), 1);
    states.into_iter().next().unwrap()
}

async fn check_resumed_progress(event: WorkerEvent, tool: SemanticToolCondition) {
    let (state, _dir) = test_server_state();
    let execution = spawned_worker(&state);
    state
        .live_worker_states
        .set_progress_fidelity(SLOT, ProgressFidelity::Rich);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old = now - 3 * 60 * 60;
    // Keep the same visible activity/tool across the resume. Only the
    // checkpoint changes, which used to be invisible to broadcast dedup.
    for event in [
        pre_tool_use(&execution).event,
        if tool == SemanticToolCondition::Yielded {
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
    if tool == SemanticToolCondition::Yielded {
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
        tokio::time::timeout(std::time::Duration::from_millis(50), sink.next())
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
    )
    .await;
}

#[tokio::test]
async fn repeated_tool_completion_publishes_recovery_without_changing_activity() {
    check_resumed_progress(post_tool_use("unused").event, SemanticToolCondition::Idle).await;
}

#[tokio::test]
async fn model_output_publishes_recovery_without_changing_activity() {
    check_resumed_progress(
        WorkerEvent::ModelProgress {
            session_id: "codex-session".into(),
        },
        SemanticToolCondition::Idle,
    )
    .await;
}
