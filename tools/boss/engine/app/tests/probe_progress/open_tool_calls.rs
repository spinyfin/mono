//! Tool calls that never complete, driven through the production hung-worker
//! reconciliation: the worker is asked, and never recovered for it.

use super::*;

use crate::semantic_progress_ingress::hung_workers::{open, seed, seed_agy_run};
use boss_engine_live_worker_state::HookOrigin;
use boss_engine_live_worker_state::iso8601_utc;
use boss_engine_live_worker_state::semantic_progress::{
    SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition,
};
use boss_engine_runtime::hung_worker::OPEN_TOOL_HANG_LIMIT_SECS;
use boss_engine_runtime::test_support::{create_active_chore, create_product};
use boss_engine_utils::epoch_time::now_epoch_secs;

const MINUTE: i64 = 60;
const SESSION: &str = "driver-session";

/// An `agy` transcript whose `run_command` moved to the background.
fn background_transcript(launched_at: i64) -> String {
    [
        serde_json::json!({
            "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": "python3 probe.py"}}],
        }),
        serde_json::json!({
            "step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "RUNNING",
            "created_at": iso8601_utc(launched_at),
            "content": "Tool is running as a background task with task id: cid-1/task-2\n",
        }),
    ]
    .map(|row| format!("{row}\n"))
    .concat()
}

/// Seed a checkpoint the way an engine restart restores one.
fn restore(state: &ServerState, slot: u8, tool_condition: SemanticToolCondition, progress_at: i64) {
    state.live_worker_states.seed_semantic_progress(
        slot,
        &SemanticProgressCheckpoint {
            progress_at: iso8601_utc(progress_at),
            tool_condition,
            turn_condition: SemanticTurnCondition::InTurn,
        },
    );
}

fn tool_condition(state: &ServerState) -> SemanticToolCondition {
    state
        .live_worker_states
        .semantic_progress_for_slot(1)
        .unwrap()
        .tool_condition
}

struct LiveTerminal;

#[async_trait::async_trait]
impl boss_engine_runtime::stale_worker_sweep::WorkerTerminalInspector for LiveTerminal {
    async fn inspect(
        &self,
        _: &str,
    ) -> anyhow::Result<Option<boss_engine_runtime::stale_worker_sweep::TerminalLiveness>> {
        Ok(Some(boss_engine_runtime::stale_worker_sweep::TerminalLiveness::Alive {
            session_name: "test-worker".into(),
            window_activity_epoch_secs: None,
            pane_current_command: None,
        }))
    }
}

async fn assert_stale_sweep_protects(state: &ServerState, run: &str, launched_at: i64) {
    use boss_engine_runtime::stale_worker_sweep::*;
    state.work_db.force_started_at_for_test(run, launched_at).unwrap();
    let events = boss_dispatch_events::RecordingDispatchEventSink::new();
    let result = run_one_pass_with_terminal(
        &state.work_db,
        &state.live_worker_states,
        Some(&LiveTerminal),
        state.execution_coordinator.clone(),
        &events,
        StaleWorkerSweepControls {
            reaper: state,
            hold_registry: &state.hold_registry,
            cube_client: state.cube_client.as_ref(),
        },
        StaleWorkerThresholds {
            stale_threshold_secs: 30 * MINUTE,
            auto_reap_threshold_secs: 30 * MINUTE,
        },
    )
    .await;
    assert_eq!(result.reaped, 0);
    assert_eq!(result.alive_and_working, 1);
    assert_eq!(result.genuinely_stuck, 0);
}

fn is_hung(state: &ServerState) -> bool {
    state.live_worker_states_snapshot()[0].hung_since.is_some()
}

#[tokio::test]
async fn hung_background_task_is_yielded_and_asked_once_its_exemption_expires() {
    let (state, dir) = test_server_state();
    let launched_at = now_epoch_secs() - 50 * MINUTE;
    let transcript = background_transcript(launched_at);
    let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at - 1, Some(&transcript));
    // The call starts and its PostToolUse never arrives.
    state.live_worker_states.apply_hook_event(
        1,
        HookOrigin {
            ingress_seq: None,
            from_subagent: false,
            observed_at_ms: Some(launched_at * 1000),
        },
        &WorkerEvent::PreToolUse {
            session_id: SESSION.into(),
            tool_name: "run_command".into(),
            tool_input: serde_json::Value::Null,
        },
    );
    assert_eq!(tool_condition(&state), SemanticToolCondition::InFlight);

    state.refresh_worker_liveness().await.unwrap();

    assert_eq!(tool_condition(&state), SemanticToolCondition::Yielded);
    let persisted = state
        .work_db
        .get_run_semantic_progress_checkpoint(&run)
        .unwrap()
        .unwrap();
    assert_eq!(persisted.tool_condition, SemanticToolCondition::Yielded);
    assert!(is_hung(&state));
    assert_eq!(open(&state), 1);
    let question = state.pop_pending_probe(&run).expect("the worker must be asked");
    assert!(question.text.contains("declare that wait"), "got: {}", question.text);
}

#[tokio::test]
async fn live_daemon_launch_is_yielded() {
    let (state, dir) = test_server_state();
    let launched_at = now_epoch_secs() - 50 * MINUTE;
    let transcript =
        background_transcript(launched_at).replace("\"CommandLine\":", "\"IsDaemon\":true,\"CommandLine\":");
    let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at - 1, Some(&transcript));
    state.live_worker_states.apply_hook_event(
        1,
        HookOrigin {
            ingress_seq: None,
            from_subagent: false,
            observed_at_ms: Some(launched_at * 1000),
        },
        &WorkerEvent::PreToolUse {
            session_id: SESSION.into(),
            tool_name: "run_command".into(),
            tool_input: serde_json::Value::Null,
        },
    );

    state.refresh_worker_liveness().await.unwrap();

    assert_eq!(tool_condition(&state), SemanticToolCondition::Yielded);
    assert!(state.pop_pending_probe(&run).is_some());
}

#[tokio::test]
async fn engine_restart_mid_wait_keeps_the_exemption_and_then_asks() {
    for (age, asked) in [(10 * MINUTE, false), (50 * MINUTE, true)] {
        let (state, dir) = test_server_state();
        let launched_at = now_epoch_secs() - age;
        let transcript = background_transcript(launched_at);
        let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at, Some(&transcript));
        restore(&state, 1, SemanticToolCondition::InFlight, launched_at);

        state.refresh_worker_liveness().await.unwrap();

        assert_eq!(tool_condition(&state), SemanticToolCondition::Yielded, "age {age}");
        assert_eq!(is_hung(&state), asked, "age {age}");
        assert_eq!(state.pop_pending_probe(&run).is_some(), asked, "age {age}");
    }
}

#[tokio::test]
async fn growing_background_log_is_only_asked_and_a_declared_wait_holds_it_off() {
    use std::io::Write;
    let (state, dir) = test_server_state();
    let now = now_epoch_secs();
    let launched_at = now - 50 * MINUTE;
    let log = dir.path().join("background-build.log");
    let transcript = background_transcript(launched_at).replace(
        "task id: cid-1/task-2",
        &format!("task id: cid-1/task-2\\nTask logs are available at: {}", log.display()),
    );
    let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at, Some(&transcript));
    restore(&state, 1, SemanticToolCondition::InFlight, launched_at);
    let mut output = std::fs::File::create(&log).unwrap();
    for chunk in 0..3 {
        writeln!(output, "build output {chunk}").unwrap();
        output.flush().unwrap();
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(tool_condition(&state), SemanticToolCondition::Yielded);
        assert_stale_sweep_protects(&state, &run, launched_at).await;
        assert!(
            state
                .pending_probes_snapshot()
                .get(&run)
                .is_none_or(|probes| probes.iter().all(|probe| !probe.interrupt))
        );
        assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
        assert_eq!(state.live_worker_states_snapshot().len(), 1);
    }
    assert!(state.pop_pending_probe(&run).is_some());
    assert!(state.pop_pending_probe(&run).is_none());
    state
        .wait_registry
        .declare(&run, "Waiting for build output".into(), None, 900, now)
        .unwrap();
    writeln!(output, "more output while waiting").unwrap();
    state.refresh_worker_liveness().await.unwrap();
    assert!(!is_hung(&state));
    assert!(state.pop_pending_probe(&run).is_none());
    assert_eq!(state.live_worker_states_snapshot().len(), 1);
}

#[tokio::test]
async fn restored_yielded_call_survives_unrelated_tools_and_stale_sweeps() {
    for restored in [SemanticToolCondition::InFlight, SemanticToolCondition::Yielded] {
        let (state, dir) = test_server_state();
        let launched_at = now_epoch_secs() - 50 * MINUTE;
        let transcript = background_transcript(launched_at);
        let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at, Some(&transcript));
        restore(&state, 1, restored, launched_at);
        state.refresh_worker_liveness().await.unwrap();
        for post in [false, true] {
            let event = if post {
                WorkerEvent::PostToolUse {
                    session_id: SESSION.into(),
                    tool_name: "Read".into(),
                    tool_input: serde_json::Value::Null,
                    tool_response: serde_json::Value::Null,
                }
            } else {
                WorkerEvent::PreToolUse {
                    session_id: SESSION.into(),
                    tool_name: "Read".into(),
                    tool_input: serde_json::Value::Null,
                }
            };
            state.live_worker_states.apply_hook_event(
                1,
                HookOrigin {
                    observed_at_ms: Some(launched_at * 1000),
                    ..Default::default()
                },
                &event,
            );
        }
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(tool_condition(&state), SemanticToolCondition::Yielded);
        assert_stale_sweep_protects(&state, &run, launched_at).await;
        assert_eq!(state.live_worker_states_snapshot().len(), 1);
        assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
    }
}

#[tokio::test]
async fn unknown_turn_and_daemon_launch_keep_the_restored_foreground_bound() {
    for (unknown, daemon) in [(true, false), (false, true)] {
        let (state, dir) = test_server_state();
        let launched_at = now_epoch_secs() - OPEN_TOOL_HANG_LIMIT_SECS - MINUTE;
        let mut transcript = background_transcript(launched_at);
        if daemon {
            transcript = transcript.replace("\"CommandLine\":", "\"IsDaemon\":true,\"CommandLine\":");
        }
        let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at, Some(&transcript));
        state.live_worker_states.seed_semantic_progress(
            1,
            &SemanticProgressCheckpoint {
                progress_at: iso8601_utc(launched_at),
                tool_condition: SemanticToolCondition::InFlight,
                turn_condition: if unknown {
                    SemanticTurnCondition::Unknown
                } else {
                    SemanticTurnCondition::InTurn
                },
            },
        );
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(tool_condition(&state), SemanticToolCondition::InFlight);
        assert!(state.pop_pending_probe(&run).is_some());
    }
}

#[tokio::test]
async fn disabling_the_switch_protects_already_converted_and_restored_calls() {
    for restored in [SemanticToolCondition::InFlight, SemanticToolCondition::Yielded] {
        let (state, dir) = test_server_state();
        let launched_at = now_epoch_secs() - 50 * MINUTE;
        let transcript = background_transcript(launched_at);
        let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at, Some(&transcript));
        restore(&state, 1, restored, launched_at);
        state.refresh_worker_liveness().await.unwrap();
        assert_eq!(tool_condition(&state), SemanticToolCondition::Yielded);
        state.pop_pending_probe(&run);
        state.feature_flags.set("bounded_tool_hang_probe", false).unwrap();
        state.refresh_worker_liveness().await.unwrap();
        assert!(!is_hung(&state));
        assert!(state.pop_pending_probe(&run).is_none());
        assert_eq!(state.live_worker_states_snapshot().len(), 1);
        assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
    }
}

#[tokio::test]
async fn declared_wait_holds_off_the_question_until_it_expires() {
    let (state, dir) = test_server_state();
    let now = now_epoch_secs();
    let launched_at = now - 50 * MINUTE;
    let transcript = background_transcript(launched_at);
    let (run, _, _) = seed_agy_run(&state, &dir, 1, launched_at, Some(&transcript));
    restore(&state, 1, SemanticToolCondition::InFlight, launched_at);
    state
        .wait_registry
        .declare(&run, "Waiting for a long build".into(), None, 900, now)
        .unwrap();

    state.refresh_worker_liveness().await.unwrap();
    assert!(!is_hung(&state));
    assert!(state.pop_pending_probe(&run).is_none());

    state
        .wait_registry
        .declare(&run, "Waiting for a long build".into(), None, 900, now - 901)
        .unwrap();
    state.refresh_worker_liveness().await.unwrap();
    assert!(is_hung(&state));
    assert!(state.pop_pending_probe(&run).is_some());
}

#[tokio::test]
async fn missing_post_tool_use_is_bounded_for_a_foreground_call() {
    let now = now_epoch_secs();
    for (age, enabled, asked) in [
        (OPEN_TOOL_HANG_LIMIT_SECS - 10 * MINUTE, true, false),
        (OPEN_TOOL_HANG_LIMIT_SECS + MINUTE, true, true),
        (OPEN_TOOL_HANG_LIMIT_SECS + MINUTE, false, false),
    ] {
        let (state, _dir) = test_server_state();
        state.feature_flags.set("bounded_tool_hang_probe", enabled).unwrap();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "missing post tool use");
        seed(&state, &item, 1);
        restore(&state, 1, SemanticToolCondition::InFlight, now - age);

        state.refresh_worker_liveness().await.unwrap();

        assert_eq!(is_hung(&state), asked, "age {age}, flag {enabled}");
        assert_eq!(
            state.pop_pending_probe("run-1").is_some(),
            asked,
            "age {age}, flag {enabled}"
        );
        assert_eq!(state.live_worker_states_snapshot().len(), 1);
    }
}
