//! Shared progress-ingress writes the semantic checkpoint; engine-synthesized
//! display timestamps do not.

use super::*;

use boss_engine_live_worker_state::STALLED_SPAWN_THRESHOLD_SECS;
use boss_engine_live_worker_state::semantic_progress::{SemanticToolCondition, SemanticTurnCondition};
use boss_engine_runtime::test_support::*;
use boss_protocol::RequestExecutionInput;
use boss_protocol::WorkerEvent;

const SLOT: u8 = 1;
const SESSION: &str = "driver-session";

#[path = "hung_progress_broadcast.rs"]
mod hung_progress_broadcast;

#[tokio::test]
async fn yielded_control_checkpoint_survives_persistence_and_resume() {
    let (state, _dir) = test_server_state();
    let execution = spawned_worker(&state);
    dispatch_worker_event_fanout(&state, &pre_tool_use(&execution)).await;
    for (awaiting_model, expected) in [
        (true, SemanticToolCondition::Yielded),
        (false, SemanticToolCondition::InFlight),
    ] {
        dispatch_worker_event_fanout(
            &state,
            &hook(
                WorkerEvent::ToolPoll {
                    session_id: SESSION.into(),
                    awaiting_model,
                },
                &execution,
            ),
        )
        .await;
        let checkpoint = state
            .work_db
            .get_run_semantic_progress_checkpoint(&execution)
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.tool_condition, expected);
        assert_eq!(checkpoint.turn_condition, SemanticTurnCondition::InTurn);
        let restored = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
        restored.register_spawn(2, "restored", "codex", 0, None);
        restored.seed_semantic_progress(2, &checkpoint);
        assert_eq!(restored.semantic_progress_for_slot(2), Some(checkpoint));
    }
}

#[tokio::test]
async fn background_notification_preserves_hang_deadline_through_ingress() {
    let (state, _dir) = test_server_state();
    let execution = spawned_worker(&state);
    state.live_worker_states.set_awaiting_input_capable(SLOT, false);
    let checkpoint = boss_engine_live_worker_state::semantic_progress::SemanticProgressCheckpoint {
        progress_at: boss_engine_live_worker_state::iso8601_utc(1000),
        tool_condition: SemanticToolCondition::Idle,
        turn_condition: SemanticTurnCondition::InTurn,
    };
    state.live_worker_states.seed_semantic_progress(SLOT, &checkpoint);
    state
        .work_db
        .record_semantic_checkpoint(&execution, &checkpoint)
        .unwrap();
    dispatch_worker_event_fanout(
        &state,
        &hook(
            WorkerEvent::Notification {
                session_id: "grok-session".into(),
                message: "Background task completed: build".into(),
            },
            &execution,
        ),
    )
    .await;
    assert_eq!(
        state.work_db.get_run_semantic_progress_checkpoint(&execution).unwrap(),
        Some(checkpoint.clone())
    );
    assert_eq!(
        state.live_worker_states.semantic_progress_for_slot(SLOT),
        Some(checkpoint.clone())
    );
    assert_eq!(
        boss_engine_runtime::hung_worker::hung_since(
            &state.live_worker_states.get(SLOT).unwrap(),
            Some(&checkpoint),
            boss_engine_driver::ProgressFidelity::Rich,
            boss_engine_runtime::hung_worker::HungSignals {
                tool_completed_since_prompt: state.live_worker_states.tool_completed_since_prompt(SLOT),
                ..Default::default()
            },
            1900,
        ),
        Some(checkpoint.progress_at)
    );
}

fn spawned_worker(server_state: &ServerState) -> String {
    spawned_worker_for_item(server_state).0
}

/// Like [`spawned_worker`], also returning the governing work item id.
fn spawned_worker_for_item(server_state: &ServerState) -> (String, String) {
    let db = server_state.work_db.as_ref();
    let product = create_test_product_with_repo(db, "p", Some("git@example.com:p.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), "c");
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();
    let (_exec, run) = db
        .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    finish_run_worker_pane_alive(db, &execution.id, &run.id, Some("Spawned worker pane in slot 1."));
    server_state
        .live_worker_states
        .register_spawn(SLOT, execution.id.clone(), "claude-opus-4-7", 4242, None);
    server_state.worker_registry.register_run_slot(&execution.id, SLOT);
    (execution.id, chore.id)
}

fn hook(event: WorkerEvent, execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::for_test(event, Some(execution_id.to_owned()), None)
}

fn pre_tool_use(execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::PreToolUse {
            session_id: SESSION.into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::Value::Null,
        },
        execution_id,
    )
}

fn post_tool_use(execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::PostToolUse {
            session_id: SESSION.into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::Value::Null,
            tool_response: serde_json::Value::Null,
        },
        execution_id,
    )
}

fn session_start(execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::SessionStart {
            session_id: SESSION.into(),
            source: boss_protocol::SessionStartSource::Startup,
            model: None,
        },
        execution_id,
    )
}

fn user_prompt_submit(execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::UserPromptSubmit {
            session_id: SESSION.into(),
            prompt: String::new(),
        },
        execution_id,
    )
}

fn stop(execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::Stop {
            session_id: SESSION.into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        execution_id,
    )
}

fn notification(execution_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::Notification {
            session_id: SESSION.into(),
            message: "guard-trace replay".into(),
        },
        execution_id,
    )
}

#[tokio::test]
async fn ingress_persists_driver_originated_progress_and_tool_condition() {
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);

    dispatch_worker_event_fanout(&server_state, &pre_tool_use(&execution_id)).await;
    let in_flight = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&execution_id)
        .unwrap()
        .expect("pre-tool-use must persist a checkpoint");
    assert_eq!(in_flight.tool_condition, SemanticToolCondition::InFlight);
    assert_eq!(
        server_state
            .live_worker_states
            .semantic_progress_for_slot(SLOT)
            .unwrap()
            .tool_condition,
        SemanticToolCondition::InFlight,
    );

    dispatch_worker_event_fanout(&server_state, &post_tool_use(&execution_id)).await;
    let idle = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&execution_id)
        .unwrap()
        .unwrap();
    assert_eq!(idle.tool_condition, SemanticToolCondition::Idle);
}

/// End to end through the durable checkpoint. A
/// worker is mid-turn with its last tool call balanced — exactly what a Codex
/// worker waiting on its own background command looks like, since the
/// rollout translator announces the command once and its continuation polls
/// emit nothing. The engine restarts; boot adoption rebuilds the slot in a
/// fresh registry from the checkpoint alone. The rebuilt slot must read
/// `Working`, not `Idle`: the driver never reported a turn boundary.
#[tokio::test]
async fn a_rebuilt_slot_reads_working_for_a_turn_the_driver_never_ended() {
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);

    dispatch_worker_event_fanout(&server_state, &user_prompt_submit(&execution_id)).await;
    dispatch_worker_event_fanout(&server_state, &pre_tool_use(&execution_id)).await;
    dispatch_worker_event_fanout(&server_state, &post_tool_use(&execution_id)).await;

    let checkpoint = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&execution_id)
        .unwrap()
        .expect("tool boundaries persist a checkpoint");
    assert_eq!(checkpoint.tool_condition, SemanticToolCondition::Idle);
    assert_eq!(
        checkpoint.turn_condition,
        SemanticTurnCondition::InTurn,
        "a balanced tool call leaves the turn open",
    );

    // Engine restart: a fresh registry, seeded only from the row.
    let rebuilt = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
    rebuilt.register_readoption(
        SLOT,
        execution_id.clone(),
        "codex",
        4242,
        None,
        false,
        boss_engine_live_worker_state::LiveSpawnRouting::none(),
        boss_engine_live_worker_state::ReadoptionEvidence::LiveShellPid,
    );
    rebuilt.seed_semantic_progress(SLOT, &checkpoint);
    let seeded = rebuilt.get(SLOT).unwrap();
    assert_eq!(
        seeded.activity,
        boss_protocol::WorkerActivity::Working,
        "a worker whose turn is in progress is busy for the whole turn, \
         including while it waits on its own background command",
    );
    assert_eq!(seeded.current_tool, None);

    // And once the driver does end the turn, the same path reads idle.
    dispatch_worker_event_fanout(&server_state, &stop(&execution_id)).await;
    let ended = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&execution_id)
        .unwrap()
        .unwrap();
    assert_eq!(ended.turn_condition, SemanticTurnCondition::Ended);
    let rebuilt_after_stop = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
    rebuilt_after_stop.register_readoption(
        SLOT,
        execution_id.clone(),
        "codex",
        4242,
        None,
        false,
        boss_engine_live_worker_state::LiveSpawnRouting::none(),
        boss_engine_live_worker_state::ReadoptionEvidence::LiveShellPid,
    );
    rebuilt_after_stop.seed_semantic_progress(SLOT, &ended);
    assert_eq!(
        rebuilt_after_stop.get(SLOT).unwrap().activity,
        boss_protocol::WorkerActivity::Idle,
    );
}

#[tokio::test]
async fn session_start_ingress_does_not_coerce_unknown_to_idle() {
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);

    dispatch_worker_event_fanout(&server_state, &session_start(&execution_id)).await;
    let checkpoint = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&execution_id)
        .unwrap()
        .expect("session start is driver-originated progress");
    assert_eq!(checkpoint.tool_condition, SemanticToolCondition::Unknown);
    assert_eq!(
        checkpoint.turn_condition,
        SemanticTurnCondition::Unknown,
        "session start is not turn activity either",
    );
}

#[tokio::test]
async fn notification_after_pre_tool_use_leaves_the_checkpoint_in_flight() {
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);

    dispatch_worker_event_fanout(&server_state, &pre_tool_use(&execution_id)).await;
    dispatch_worker_event_fanout(&server_state, &notification(&execution_id)).await;

    let checkpoint = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&execution_id)
        .unwrap()
        .expect("notification is driver-originated progress time");
    assert_eq!(
        checkpoint.tool_condition,
        SemanticToolCondition::InFlight,
        "a Notification must not durably clear an in-flight tool for a driver that doesn't trust it",
    );
}

#[test]
fn mark_stalled_spawns_does_not_write_semantic_progress() {
    let reg = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
    reg.register_spawn(SLOT, "run-a", "claude-opus-4-7", 4242, None);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    reg.set_spawn_time_for_test(SLOT, now - (STALLED_SPAWN_THRESHOLD_SECS + 5));
    assert_eq!(reg.mark_stalled_spawns(now, STALLED_SPAWN_THRESHOLD_SECS), vec![SLOT]);
    assert!(
        reg.get(SLOT).unwrap().last_event_at.is_some(),
        "stall handling synthesizes a display timestamp",
    );
    assert!(
        reg.semantic_progress_for_slot(SLOT).is_none(),
        "an engine-synthesized display timestamp must not count as driver-originated progress",
    );
}

#[test]
fn mark_errored_does_not_write_semantic_progress() {
    let reg = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
    reg.register_spawn(SLOT, "run-a", "claude-opus-4-7", 4242, None);
    assert!(reg.mark_errored(SLOT));
    assert!(
        reg.get(SLOT).unwrap().last_event_at.is_some(),
        "error handling synthesizes a display timestamp",
    );
    assert!(
        reg.semantic_progress_for_slot(SLOT).is_none(),
        "mark_errored is engine inference, not driver progress",
    );
}

#[tokio::test]
async fn no_slot_subagent_tool_hooks_preserve_an_ended_turn() {
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);
    dispatch_worker_event_fanout(&server_state, &stop(&execution_id)).await;
    server_state.worker_registry.take_slot_for_run(&execution_id);
    server_state.live_worker_states.release_slot(SLOT);
    for mut event in [pre_tool_use(&execution_id), post_tool_use(&execution_id)] {
        event.connection.from_subagent = true;
        dispatch_worker_event_fanout(&server_state, &event).await;
        assert_reseeded_turn(
            &server_state,
            &execution_id,
            SemanticTurnCondition::Ended,
            boss_protocol::WorkerActivity::Idle,
        );
    }
}

fn assert_reseeded_turn(
    server_state: &ServerState,
    execution_id: &str,
    turn: SemanticTurnCondition,
    activity: boss_protocol::WorkerActivity,
) {
    let checkpoint = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(execution_id)
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint.turn_condition, turn);
    let rebuilt = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
    rebuilt.register_readoption(
        SLOT,
        execution_id,
        "codex",
        4242,
        None,
        false,
        boss_engine_live_worker_state::LiveSpawnRouting::none(),
        boss_engine_live_worker_state::ReadoptionEvidence::LiveShellPid,
    );
    rebuilt.seed_semantic_progress(SLOT, &checkpoint);
    assert_eq!(rebuilt.get(SLOT).unwrap().activity, activity);
}

#[tokio::test]
async fn an_older_accepted_dispatch_persists_the_latest_checkpoint() {
    use boss_engine_live_worker_state::HookOrigin;
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);
    let (captured_tx, captured_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let older_state = server_state.clone();
    let older_id = execution_id.clone();
    let older = std::thread::spawn(move || {
        let applied = older_state.live_worker_states.apply_hook_event(
            SLOT,
            HookOrigin {
                ingress_seq: Some(3),
                from_subagent: false,
                observed_at_ms: None,
            },
            &stop(&older_id).event,
        );
        assert!(matches!(
            applied.outcome,
            boss_engine_live_worker_state::ApplyEventOutcome::Applied { .. }
        ));
        let captured = older_state.live_worker_states.semantic_progress_for_slot(SLOT).unwrap();
        assert_eq!(captured.turn_condition, SemanticTurnCondition::Ended);
        captured_tx.send(()).unwrap();
        resume_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        // The dispatcher must refresh under the lock and keep it through
        // persistence, never write the snapshot captured before the pause.
        crate::app::worker_events::persist_applied_semantic_progress(
            &older_state,
            &older_id,
            SLOT,
            &stop(&older_id),
            &applied.outcome,
        );
    });
    captured_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    let mut newer = pre_tool_use(&execution_id);
    newer.connection.ingress_seq = Some(4);
    dispatch_worker_event_fanout(&server_state, &newer).await;
    assert_reseeded_turn(
        &server_state,
        &execution_id,
        SemanticTurnCondition::InTurn,
        boss_protocol::WorkerActivity::Working,
    );
    resume_tx.send(()).unwrap();
    older.join().unwrap();
    assert_reseeded_turn(
        &server_state,
        &execution_id,
        SemanticTurnCondition::InTurn,
        boss_protocol::WorkerActivity::Working,
    );
}

/// The persistence callback talks to the database, whose connection holders
/// (dispatch's live-run check) take the registry mutex. The registry mutex
/// must therefore not be held while the callback runs, or the two orders
/// deadlock.
#[test]
fn semantic_checkpoint_persistence_does_not_hold_the_registry_mutex() {
    let (server_state, _dir) = test_server_state();
    let execution_id = spawned_worker(&server_state);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let state = server_state.clone();
    std::thread::spawn(move || {
        let run_id = execution_id.clone();
        state.live_worker_states.with_semantic_progress(SLOT, &run_id, |_| {
            // Re-taking the registry mutex here self-deadlocks if it is held.
            let _ = state.live_worker_states.is_run_live(&execution_id);
        });
        done_tx.send(()).unwrap();
    });
    done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("with_semantic_progress held the registry mutex across the callback");
}

/// `request_execution_with_live_check` holds the DB connection while its
/// closure takes the registry mutex; hook dispatch applies an event and then
/// persists its checkpoint to the DB. Overlap the two deterministically: the
/// live check parks inside the closure (DB connection held) until dispatch has
/// applied its event, then checks liveness. Both must finish.
#[test]
fn live_check_and_hook_dispatch_do_not_deadlock() {
    let wait = std::time::Duration::from_secs(20);
    let (server_state, _dir) = test_server_state();
    let (execution_id, work_item_id) = spawned_worker_for_item(&server_state);
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();
    let (live_done_tx, live_done_rx) = std::sync::mpsc::channel();
    let (dispatch_done_tx, dispatch_done_rx) = std::sync::mpsc::channel();
    let (persist_boundary_tx, persist_boundary_rx) = std::sync::mpsc::channel();
    *server_state
        .live_worker_states
        .test_hooks
        .persist_boundary
        .lock()
        .unwrap() = Some(persist_boundary_tx);

    let live_state = server_state.clone();
    let live_check = std::thread::spawn(move || {
        let registry = live_state.live_worker_states.clone();
        let result = live_state.work_db.request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(work_item_id).build(),
            |run_id| {
                inside_tx.send(()).unwrap();
                // Wait until dispatch is inside persistence (persist lock held,
                // checkpoint captured), then check liveness while still holding
                // the DB connection. Dispatch cannot finish until we return.
                persist_boundary_rx
                    .recv_timeout(wait)
                    .expect("dispatch never reached the persistence boundary");
                registry.is_run_live(run_id)
            },
        );
        live_done_tx.send(result.is_ok()).unwrap();
    });
    inside_rx.recv_timeout(wait).expect("live-check closure never ran");

    let dispatch_state = server_state.clone();
    let dispatch_id = execution_id.clone();
    let dispatch = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(dispatch_live_worker_state(&dispatch_state, &pre_tool_use(&dispatch_id)));
        dispatch_done_tx.send(()).unwrap();
    });
    assert!(
        live_done_rx
            .recv_timeout(wait)
            .expect("request_execution_with_live_check deadlocked"),
        "live check should succeed"
    );
    dispatch_done_rx.recv_timeout(wait).expect("hook dispatch deadlocked");
    live_check.join().unwrap();
    dispatch.join().unwrap();
}

/// A dispatch paused after applying its event must not write another run's
/// checkpoint if its slot is released and re-leased in the meantime.
#[tokio::test]
async fn a_recycled_slot_never_leaks_its_checkpoint_to_the_prior_run() {
    use boss_engine_live_worker_state::HookOrigin;
    let (server_state, _dir) = test_server_state();
    let run_a = spawned_worker(&server_state);
    let applied = server_state.live_worker_states.apply_hook_event(
        SLOT,
        HookOrigin {
            ingress_seq: Some(1),
            from_subagent: false,
            observed_at_ms: None,
        },
        &stop(&run_a).event,
    );
    assert!(matches!(
        applied.outcome,
        boss_engine_live_worker_state::ApplyEventOutcome::Applied { .. }
    ));

    // A newer event persists the opposite state before the old Stop resumes.
    let mut newer = pre_tool_use(&run_a);
    newer.connection.ingress_seq = Some(2);
    dispatch_live_worker_state(&server_state, &newer).await;
    let newer_checkpoint = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&run_a)
        .unwrap()
        .unwrap();
    assert_eq!(newer_checkpoint.turn_condition, SemanticTurnCondition::InTurn);

    // Run A's slot is recycled to run B, which has its own (ended-turn) state.
    server_state.live_worker_states.release_slot(SLOT);
    server_state
        .live_worker_states
        .register_spawn(SLOT, "run-b", "claude-opus-4-7", 4343, None);
    server_state.live_worker_states.apply_hook_event(
        SLOT,
        HookOrigin {
            ingress_seq: Some(1),
            from_subagent: false,
            observed_at_ms: None,
        },
        &stop("run-b").event,
    );
    let b_checkpoint = server_state
        .live_worker_states
        .semantic_progress_for_slot(SLOT)
        .unwrap();
    assert_eq!(b_checkpoint.turn_condition, SemanticTurnCondition::Ended);

    // A's paused persistence resumes: it must not see B's checkpoint.
    let seen = server_state
        .live_worker_states
        .with_semantic_progress(SLOT, &run_a, |settled| settled);
    assert!(seen.is_none(), "run A captured run B's checkpoint: {seen:?}");
    crate::app::worker_events::persist_applied_semantic_progress(
        &server_state,
        &run_a,
        SLOT,
        &stop(&run_a),
        &applied.outcome,
    );
    let a_row = server_state
        .work_db
        .get_run_semantic_progress_checkpoint(&run_a)
        .unwrap()
        .expect("run A still records its own progress");
    assert_eq!(a_row.turn_condition, newer_checkpoint.turn_condition);
    assert_eq!(a_row.tool_condition, newer_checkpoint.tool_condition);
    assert!(
        server_state
            .work_db
            .get_run_semantic_progress_checkpoint("run-b")
            .unwrap()
            .is_none(),
        "A's persistence must not write B's row"
    );
}

mod hung_workers {
    use super::*;
    use boss_engine_driver::ProgressFidelity;
    use boss_engine_live_worker_state::semantic_progress::{
        SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition,
    };
    use boss_engine_runtime::test_support::{create_active_chore, create_product};
    use boss_engine_storage_values::attention_kinds::HUNG_WORKER_ATTENTION_KIND;
    use boss_protocol::{WorkItemBinding, WorkerEvent};
    use std::collections::HashMap;

    fn seed(state: &ServerState, item: &str, slot: u8) {
        let run = format!("run-{slot}");
        state.live_worker_states.register_spawn(
            slot,
            &run,
            "grok",
            0,
            Some(WorkItemBinding {
                work_item_id: item.into(),
                work_item_name: "hung test".into(),
                execution_id: run.clone(),
            }),
        );
        state.live_worker_states.set_awaiting_input_capable(slot, false);
        state
            .live_worker_states
            .set_progress_fidelity(slot, ProgressFidelity::Rich);
        state.live_worker_states.seed_semantic_progress(
            slot,
            &SemanticProgressCheckpoint {
                progress_at: boss_engine_live_worker_state::iso8601_utc(1000),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );
    }

    fn open(state: &ServerState) -> usize {
        state
            .work_db
            .list_open_attention_items_of_kind(HUNG_WORKER_ATTENTION_KIND)
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn hung_warning_recovers_and_preserves_a_hung_sibling() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "hung warning");
        seed(&state, &item, 1);
        seed(&state, &item, 2);
        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        let checkpoint = state.live_worker_states.semantic_progress_for_slot(1);
        state.live_worker_states.apply_event(
            1,
            &WorkerEvent::Notification {
                session_id: "grok".into(),
                message: "Background task completed: build".into(),
            },
        );
        assert_eq!(state.live_worker_states.semantic_progress_for_slot(1), checkpoint);
        assert!(!state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        state.live_worker_states.apply_event(
            1,
            &WorkerEvent::ModelProgress {
                session_id: "grok".into(),
            },
        );
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        state.live_worker_states.release_slot(2);
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 0);
        state.live_worker_states.release_slot(1);
        assert!(state.refresh_hung_workers(&mut previous));
        assert!(!state.refresh_hung_workers(&mut previous));
    }

    #[tokio::test]
    async fn dismissed_warning_stays_dismissed_until_owner_recovers() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "dismissed warning");
        seed(&state, &item, 1);
        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        // Hung warnings use legacy work-attention rows, not attention groups.
        // Closing that row models dismissal before the next producer sweep.
        state
            .work_db
            .resolve_external_tracker_attention(&item, HUNG_WORKER_ATTENTION_KIND)
            .unwrap();
        assert!(!state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 0);
        // A hung sibling changes the snapshot without starting a new owner episode.
        seed(&state, &item, 2);
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 0);
        state.live_worker_states.release_slot(1);
        state.live_worker_states.release_slot(2);
        assert!(state.refresh_hung_workers(&mut previous));
        seed(&state, &item, 3);
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
    }

    #[tokio::test]
    async fn persisted_warning_is_resolved_with_empty_restart_cache() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "orphan warning");
        state
            .work_db
            .upsert_external_tracker_attention(&item, HUNG_WORKER_ATTENTION_KIND, "Hung", "No progress")
            .unwrap();
        assert_eq!(open(&state), 1);
        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 0);
        assert!(!state.refresh_hung_workers(&mut previous));
    }

    #[tokio::test]
    async fn persisted_warning_protects_an_execution_pending_adoption() {
        let (state, _dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "adopting warning");
        let execution = boss_engine_runtime::test_support::create_spawned_execution(&state.work_db, &item, 4242);
        state
            .work_db
            .upsert_external_tracker_attention(&item, HUNG_WORKER_ATTENTION_KIND, "Hung", "No progress")
            .unwrap();
        let mut previous = HashMap::new();
        assert!(!state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        state
            .work_db
            .mark_execution_orphaned(&execution, "worker departed")
            .unwrap();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 0);
    }

    #[tokio::test]
    async fn failed_warning_write_is_retried_without_advancing_cache() {
        let (state, dir) = test_server_state();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "retry warning");
        seed(&state, &item, 1);
        let conn = rusqlite::Connection::open(dir.path().join("state.db")).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_hung_attention BEFORE INSERT ON work_attention_items BEGIN SELECT RAISE(FAIL, 'test persistence failure'); END;").unwrap();
        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert!(previous.is_empty());
        assert_eq!(open(&state), 0);
        conn.execute_batch("DROP TRIGGER reject_hung_attention;").unwrap();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(previous.len(), 1);
        assert_eq!(open(&state), 1);
    }

    fn seed_agy_run(
        state: &ServerState,
        dir: &tempfile::TempDir,
        slot: u8,
        progress_at_epoch: i64,
        transcript_lines: Option<&str>,
    ) -> (String, String, std::path::PathBuf) {
        seed_agy_run_with_pid(
            state,
            dir,
            slot,
            progress_at_epoch,
            transcript_lines,
            std::process::id() as i32,
        )
    }

    fn seed_agy_run_with_pid(
        state: &ServerState,
        dir: &tempfile::TempDir,
        slot: u8,
        progress_at_epoch: i64,
        transcript_lines: Option<&str>,
        shell_pid: i32,
    ) -> (String, String, std::path::PathBuf) {
        let product = create_product(&state.work_db);
        state
            .work_db
            .update_work_item(
                &product,
                boss_protocol::WorkItemPatch {
                    default_driver: Some("agy".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let item = create_active_chore(&state.work_db, &product, "agy hung test");
        let exec = state
            .work_db
            .request_execution(RequestExecutionInput::builder().work_item_id(item.clone()).build())
            .unwrap();
        let (_exec, run) = state
            .work_db
            .start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        finish_run_worker_pane_alive(&state.work_db, &exec.id, &run.id, Some("Spawned agy worker."));
        state
            .work_db
            .record_execution_launch_config(&exec.id, "agy", "gemini-3.8-flash-low", None)
            .unwrap();
        let transcript_path = dir.path().join(format!("agy-{}.jsonl", exec.id));
        if let Some(contents) = transcript_lines {
            std::fs::write(&transcript_path, contents).unwrap();
            state
                .work_db
                .set_run_transcript_path_if_unset(&exec.id, transcript_path.to_str().unwrap())
                .unwrap();
        }
        state.live_worker_states.register_spawn(
            slot,
            &exec.id,
            "gemini-4-hydrogen-medium",
            shell_pid,
            Some(WorkItemBinding {
                work_item_id: item.clone(),
                work_item_name: "agy hung test".into(),
                execution_id: exec.id.clone(),
            }),
        );
        state.live_worker_states.set_awaiting_input_capable(slot, false);
        state
            .live_worker_states
            .set_progress_fidelity(slot, ProgressFidelity::Rich);
        state.live_worker_states.seed_semantic_progress(
            slot,
            &SemanticProgressCheckpoint {
                progress_at: boss_engine_live_worker_state::iso8601_utc(progress_at_epoch),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );
        (exec.id, item, transcript_path)
    }

    #[tokio::test]
    async fn agy_with_accepted_900s_wait_is_not_flagged_at_13_min_and_flagged_after_expiry() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        // 13 minutes since last progress (past the 600s first-response threshold),
        // with an accepted 900s wait that still has 2 minutes remaining.
        let (exec_id, _item, _) = seed_agy_run(&state, &dir, 1, now - 13 * 60, None);
        state
            .wait_registry
            .declare(&exec_id, "Waiting for CI checks".into(), None, 900, now - 13 * 60)
            .unwrap();

        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert_eq!(open(&state), 0);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_none());

        // Once the wait expires with no model progress, the worker is flagged.
        state
            .wait_registry
            .declare(&exec_id, "Waiting for CI checks".into(), None, 900, now - 901)
            .unwrap();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }

    #[tokio::test]
    async fn agy_with_live_background_task_is_not_flagged_until_completion() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let running_transcript = concat!(
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"gh pr checks --watch"}}]}"#,
            "\n",
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":"Tool is running as a background task with task id: cid-1/task-2\n"}"#,
            "\n",
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting for background task."}"#,
            "\n",
        );
        let (_exec_id, _item, transcript_path) = seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(running_transcript));

        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert_eq!(open(&state), 0);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_none());

        // Background task ends with no subsequent model progress -> flagged.
        let mut file = std::fs::OpenOptions::new().append(true).open(&transcript_path).unwrap();
        use std::io::Write;
        writeln!(
            file,
            r#"{{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] sender=cid-1/task-2 content=Task id \"cid-1/task-2\" finished with result:\nCommand exited with code 0."}}"#
        )
        .unwrap();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }

    #[tokio::test]
    async fn agy_silent_without_wait_or_background_task_is_still_flagged() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let (_exec_id, _item, _) = seed_agy_run(&state, &dir, 1, now - 20 * 60, None);

        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }

    const RUNNING_TRANSCRIPT: &str = concat!(
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"gh pr checks --watch"}}]}"#,
        "\n",
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":"Tool is running as a background task with task id: cid-1/task-2\n"}"#,
        "\n",
        r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting for background task."}"#,
        "\n",
    );

    /// A captured-shape row: the task id plus the `Task logs are available at:` line.
    fn running_transcript_with_log(task_log_path: &std::path::Path, extra_planner_call: &str) -> String {
        format!(
            "{}\n{}\n{}\n",
            format_args!(
                r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{{"name":"run_command","args":{{"CommandLine":"sleep 900 && gh pr checks 123"{extra_planner_call}}}}}]}}"#
            ),
            serde_json::json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "RUNNING",
                "content": format!(
                    "Tool is running as a background task with task id: cid-1/task-2\nTask logs are available at: file://{}\n",
                    task_log_path.display()
                ),
            }),
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting for background task."}"#,
        )
    }

    fn write_task_log(path: &std::path::Path, age_secs: u64) {
        let file = std::fs::File::create(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs))
            .unwrap();
    }

    #[tokio::test]
    async fn agy_quiet_live_background_task_with_stale_log_is_not_flagged() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let task_log_path = dir.path().join("task-2.log");
        // The command is alive but has written nothing for 20 minutes.
        write_task_log(&task_log_path, 20 * 60);
        let transcript = running_transcript_with_log(&task_log_path, "");
        seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(&transcript));

        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert_eq!(open(&state), 0);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_none());
    }

    #[tokio::test]
    async fn agy_background_task_with_freshly_written_log_is_not_flagged() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let task_log_path = dir.path().join("task-2.log");
        write_task_log(&task_log_path, 5);
        let transcript = running_transcript_with_log(&task_log_path, "");
        seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(&transcript));

        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert_eq!(open(&state), 0);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_none());
    }

    #[tokio::test]
    async fn agy_background_task_of_a_dead_worker_is_flagged() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let task_log_path = dir.path().join("task-2.log");
        write_task_log(&task_log_path, 5);
        let transcript = running_transcript_with_log(&task_log_path, "");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id() as i32;
        child.wait().unwrap();
        seed_agy_run_with_pid(&state, &dir, 1, now - 20 * 60, Some(&transcript), dead_pid);

        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }

    #[tokio::test]
    async fn agy_daemon_background_task_does_not_hide_a_silent_model() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let task_log_path = dir.path().join("task-2.log");
        write_task_log(&task_log_path, 5);
        let transcript = running_transcript_with_log(&task_log_path, r#","IsDaemon":true"#);
        seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(&transcript));

        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }

    #[tokio::test]
    async fn agy_launch_stamp_still_suppresses_after_the_pin_changes() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let (exec_id, item, _) = seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(RUNNING_TRANSCRIPT));
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET driver = 'claude' WHERE id = ?1",
            rusqlite::params![&item],
        )
        .unwrap();
        conn.execute(
            "UPDATE products SET default_driver = 'claude' WHERE id = (SELECT product_id FROM tasks WHERE id = ?1)",
            rusqlite::params![&item],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            state.work_db.launched_driver_slug(&exec_id).unwrap().as_deref(),
            Some("agy")
        );
        assert_ne!(
            boss_engine_completion::driver_transcript::resolve_execution_driver_slug(&state.work_db, &exec_id)
                .as_deref(),
            Some("agy"),
            "the live pin must no longer resolve to agy so this test actually covers the launch stamp"
        );

        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert_eq!(open(&state), 0);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_none());
    }

    #[tokio::test]
    async fn non_agy_driver_with_running_transcript_row_is_still_flagged() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let product = create_product(&state.work_db);
        let item = create_active_chore(&state.work_db, &product, "claude hung test");
        let exec = state
            .work_db
            .request_execution(RequestExecutionInput::builder().work_item_id(item.clone()).build())
            .unwrap();
        let (_exec, run) = state
            .work_db
            .start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        finish_run_worker_pane_alive(&state.work_db, &exec.id, &run.id, Some("Spawned claude worker."));
        state
            .work_db
            .record_execution_launch_config(&exec.id, "claude", "opus", None)
            .unwrap();
        let transcript_path = dir.path().join(format!("claude-{}.jsonl", exec.id));
        std::fs::write(&transcript_path, RUNNING_TRANSCRIPT).unwrap();
        state
            .work_db
            .set_run_transcript_path_if_unset(&exec.id, transcript_path.to_str().unwrap())
            .unwrap();
        state.live_worker_states.register_spawn(
            1,
            &exec.id,
            "opus",
            std::process::id() as i32,
            Some(WorkItemBinding {
                work_item_id: item.clone(),
                work_item_name: "claude hung test".into(),
                execution_id: exec.id.clone(),
            }),
        );
        state.live_worker_states.set_awaiting_input_capable(1, false);
        state
            .live_worker_states
            .set_progress_fidelity(1, ProgressFidelity::Rich);
        state.live_worker_states.seed_semantic_progress(
            1,
            &SemanticProgressCheckpoint {
                progress_at: boss_engine_live_worker_state::iso8601_utc(now - 20 * 60),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );

        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }

    #[tokio::test]
    async fn agy_with_expired_wait_and_live_background_task_is_not_flagged() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let (exec_id, _item, _) = seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(RUNNING_TRANSCRIPT));
        state
            .wait_registry
            .declare(&exec_id, "Waiting for CI checks".into(), None, 900, now - 901)
            .unwrap();

        let mut previous = HashMap::new();
        state.refresh_hung_workers(&mut previous);
        assert_eq!(open(&state), 0);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_none());
    }

    #[tokio::test]
    async fn agy_with_dead_worker_pid_is_flagged_despite_unmatched_running_row() {
        let (state, dir) = test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let (exec_id, _item, _) = seed_agy_run(&state, &dir, 1, now - 20 * 60, Some(RUNNING_TRANSCRIPT));
        let child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id() as i32;
        let _ = child.wait_with_output();
        state.live_worker_states.update_shell_pid(&exec_id, dead_pid);

        let mut previous = HashMap::new();
        assert!(state.refresh_hung_workers(&mut previous));
        assert_eq!(open(&state), 1);
        assert!(state.live_worker_states_snapshot()[0].hung_since.is_some());
    }
}

#[tokio::test]
async fn failed_calls_close_independently_and_silence_can_be_hung() {
    use boss_engine_driver::{AgentDriver, ProgressFidelity};
    for terminal in ["PostToolUseFailure", "PermissionDenied"] {
        let (state, _dir) = test_server_state();
        let run = spawned_worker(&state);
        for (name, id, seq, expected) in [
            ("PreToolUse", "A", 1, SemanticToolCondition::InFlight),
            ("PreToolUse", "B", 2, SemanticToolCondition::InFlight),
            (terminal, "A", 3, SemanticToolCondition::InFlight),
            ("PostToolUse", "B", 4, SemanticToolCondition::Idle),
        ] {
            let raw = serde_json::json!({"hook_event_name": name, "session_id": SESSION,
                "tool_name": "Bash", "tool_input": {}, "tool_use_id": id});
            let driver = boss_engine_driver::claude::ClaudeDriver;
            let incoming = boss_engine_runtime::events_socket::IncomingHookEvent::resolve_call(
                &driver,
                driver.normalize_progress_event(&raw).unwrap(),
                Some(run.clone()),
                None,
                None,
                boss_engine_driver::hook_tool_call_id(&raw),
            )
            .with_ingress_seq(seq)
            .with_observed_at_ms(1_000_000);
            dispatch_worker_event_fanout(&state, &incoming).await;
            let checkpoint = state.live_worker_states.semantic_progress_for_slot(SLOT).unwrap();
            assert_eq!(checkpoint.tool_condition, expected);
            assert_eq!(
                boss_engine_runtime::hung_worker::hung_since(
                    &state.live_worker_states.get(SLOT).unwrap(),
                    Some(&checkpoint),
                    ProgressFidelity::Rich,
                    boss_engine_runtime::hung_worker::HungSignals::default(),
                    2000,
                )
                .is_some(),
                expected == SemanticToolCondition::Idle
            );
        }
    }
}

#[tokio::test]
async fn late_call_completion_repairs_the_durable_checkpoint() {
    for identified in [true, false] {
        let (state, _dir) = test_server_state();
        let run = spawned_worker(&state);
        for (id, seq, post) in [("A", 1, false), ("B", 2, false), ("B", 4, true), ("A", 3, true)] {
            let event = if post {
                WorkerEvent::PostToolUse {
                    session_id: SESSION.into(),
                    tool_name: id.into(),
                    tool_input: serde_json::Value::Null,
                    tool_response: serde_json::Value::Null,
                }
            } else {
                WorkerEvent::PreToolUse {
                    session_id: SESSION.into(),
                    tool_name: id.into(),
                    tool_input: serde_json::Value::Null,
                }
            };
            let incoming = boss_engine_runtime::events_socket::IncomingHookEvent::resolve_call(
                &boss_engine_driver::claude::ClaudeDriver,
                event,
                Some(run.clone()),
                None,
                None,
                identified.then(|| id.to_owned()),
            )
            .with_ingress_seq(seq);
            dispatch_worker_event_fanout(&state, &incoming).await;
        }
        let checkpoint = state
            .work_db
            .get_run_semantic_progress_checkpoint(&run)
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.tool_condition, SemanticToolCondition::Idle);
        let restored = boss_engine_live_worker_state::LiveWorkerStateRegistry::new();
        restored.register_readoption(
            SLOT,
            &run,
            "claude",
            0,
            None,
            false,
            boss_engine_live_worker_state::LiveSpawnRouting::none(),
            boss_engine_live_worker_state::ReadoptionEvidence::LiveShellPid,
        );
        restored.seed_semantic_progress(SLOT, &checkpoint);
        assert_eq!(restored.semantic_progress_for_slot(SLOT), Some(checkpoint));
        // Engine restart builds a new slot, then seeds the durable checkpoint.
        // Display timestamps stay unset on purpose: last_event_at is also
        // written by engine inference, so copying the checkpoint onto it would
        // let a synthesized stamp masquerade as driver progress. Hung detection
        // reads the checkpoint, not those display fields.
        let display = restored.get(SLOT).unwrap();
        assert!(display.last_event_at.is_none());
        assert!(display.last_tool_ended_at.is_none());
    }
}
