//! Regression tests for Grok Build's mid-run weekly usage-limit dialog.

use super::*;

use std::sync::Arc;
use std::time::Duration;

use app::worker_events::{dispatch_probe_now, dispatch_worker_event_fanout};
use boss_engine_app_test_support::worker_fixture::WorkerFixture;
use boss_engine_completion::NUDGE_BREAKER_ATTENTION_KIND;
use boss_engine_driver::{AgentDriver, GrokDriver};
use boss_engine_recovery::execution_bookmark::LocalJj;
use boss_engine_test_git::jj::JjRepo;
use boss_observation_contracts::CompletionRequests;
use boss_protocol::{DriverTrafficSplit, ExecutionStatus, ProbeDeliveryState, StopReason, WorkerEvent};
use tmux_stub::{RecordingPaneRunner, TEST_SPAWN_TOKEN, tmux_with_runner};

const SLOT: u8 = 5;

const GROK_WEEKLY_LIMIT_PANE: &str = "\
    Worked for 12m\n\
    ╭──────────────────────────────────────────────╮\n\
    │ You hit your weekly limit                    │\n\
    │ 1 (●) Buy more credits                       │\n\
    │ 2 (○) Try again                              │\n\
    ╰──────────────────────────────────────────────╯\n\
    Shift+Tab:mode  │  Ctrl+.:shortcuts\n";

const GROK_IDLE_PANE_WITH_LIMIT_IN_SCROLLBACK: &str = "\
    Found marker: \"You hit your weekly limit\" (Buy more credits / Try again)\n\
    Worked for 19s\n\
    ╭─────────────────────────────────────────────╮\n\
    │ ❯                                           │\n\
    ╰──────────────────── Grok 4.6 (high) · always-approve ─╯\n\
    Shift+Tab:mode  │  Ctrl+.:shortcuts\n";

fn test_grok_server() -> (Arc<ServerState>, tempfile::TempDir) {
    let (state, dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .cube_client(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube))
            .execution_runner(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner))
            .pr_detector(Arc::new(FixedPrDetector(boss_engine_completion::PrStatus::None)))
            .build(),
    );
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit::new(25, 25, 25, 25))
        .unwrap();
    (state, dir)
}

async fn spawn_unpinned_grok_worker(
    state: &Arc<ServerState>,
    working: bool,
    record_bookmark: bool,
    screen: &'static str,
) -> (tempfile::TempDir, String, String, Arc<RecordingPaneRunner>) {
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &state.work_db,
        "grok-weekly-limit-product",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(
        &state.work_db,
        product.id,
        "Implement feature on unpinned driver",
    );
    let work_item_id = chore.id.clone();
    let run_id = request_manual_execution(&state.work_db, chore.id).id;
    state
        .work_db
        .record_execution_launch_config(&run_id, "grok", "grok-4.6", None)
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let workspace_path = if record_bookmark {
        let repo = JjRepo::new(root.path());
        let path = repo.worker.to_str().unwrap().to_owned();
        state
            .work_db
            .start_execution_run(&run_id, "worker-1", "mono", "lease-1", "ws-1", &path)
            .unwrap();
        let bookmark = boss_engine_recovery_fixtures::create(&LocalJj, &repo.worker, &run_id, "local")
            .await
            .unwrap();
        state.work_db.record_execution_bookmark(&bookmark).unwrap();
        path
    } else {
        let path = root.path().to_str().unwrap().to_owned();
        state
            .work_db
            .start_execution_run(&run_id, "worker-1", "mono", "lease-1", "ws-1", &path)
            .unwrap();
        path
    };
    let _ = workspace_path;
    if working {
        register_working_worker(state, &run_id, SLOT);
    } else {
        register_idle_worker(state, &run_id, SLOT);
    }
    state
        .worker_registry
        .register_tmux_run_slot(&run_id, SLOT, "boss-grok-limit");
    register_tmux_identity_for_test(state, &run_id, "boss-grok-limit", TEST_SPAWN_TOKEN);
    let runner = Arc::new(RecordingPaneRunner::alive("Python", "boss-grok-limit").capture_text(screen));
    state.set_delivery_tmux(tmux_with_runner(runner.clone()));
    state.set_tmux_override_for_test(tmux_with_runner(runner.clone()));
    (root, work_item_id, run_id, runner)
}

fn grok_stop_event(run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    let grok = GrokDriver::default();
    boss_engine_runtime::events_socket::IncomingHookEvent::resolve(
        &grok,
        WorkerEvent::Stop {
            session_id: "grok-sess".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        },
        Some(run_id.to_owned()),
        None,
        None,
    )
}

fn assert_provider_limit_requeued(state: &ServerState, work_item_id: &str, run_id: &str) {
    let ended = state.work_db.get_execution(run_id).unwrap();
    assert_eq!(ended.status, ExecutionStatus::Orphaned);
    assert!(
        ended
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with("Requeued after grok provider limit")),
        "unexpected last_error: {:?}",
        ended.last_error,
    );
    let history = state.work_db.work_item_history_snapshot(work_item_id).unwrap();
    assert_eq!(
        history
            .executions
            .iter()
            .find(|e| e.id == run_id)
            .and_then(|e| e.terminal_cause.as_deref()),
        Some("provider_limit"),
    );
}

#[tokio::test]
async fn grok_weekly_limit_dialog_mid_turn_requeues_on_available_driver_without_keystrokes_or_attentions() {
    let (state, _dir) = test_grok_server();
    let (_ws, work_item_id, run_id, runner) =
        spawn_unpinned_grok_worker(&state, true, true, GROK_WEEKLY_LIMIT_PANE).await;

    // Mid-run, Grok stalled on the weekly-limit dialog while still Working, so
    // the hung-wait monitor queues an interrupting wait probe.
    let probe_id = state.queue_interrupting_hung_wait_probe(&run_id, "declare that wait");
    let outcome = dispatch_probe_now(&state, &run_id).await;
    assert_eq!(
        outcome,
        app::ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected)
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state.work_db.get_execution(&run_id).unwrap().status == ExecutionStatus::Orphaned {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mid-turn Grok limit dialog must requeue promptly");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state.probe_lifecycle_state(&probe_id) == Some(ProbeDeliveryState::Dropped) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hung-wait probe must settle Dropped rather than Undeliverable/Abandoned");

    assert!(
        !runner.calls().iter().any(|call| call
            .iter()
            .any(|arg| matches!(arg.as_str(), "send-keys" | "paste-buffer" | "load-buffer"))),
        "no Escape, text, or Return may be sent into the Buy more credits / Try again dialog: {:?}",
        runner.calls(),
    );

    assert_provider_limit_requeued(&state, &work_item_id, &run_id);
    assert!(
        state.work_db.list_driver_exhaustion().unwrap().contains_key("grok"),
        "grok must be recorded as quota-exhausted",
    );

    let successor = state
        .work_db
        .list_ready_executions()
        .unwrap()
        .into_iter()
        .find(|exec| exec.work_item_id == work_item_id)
        .expect("unpinned task must be requeued as ready");
    let allocated = state
        .work_db
        .get_execution_driver_decision(&successor.id)
        .unwrap()
        .and_then(|d| d.driver);
    assert!(
        allocated.is_some() && allocated.as_deref() != Some("grok"),
        "successor must route to an available non-grok driver, got {allocated:?}",
    );
    assert!(
        state.work_db.list_attention_items(&run_id).unwrap().is_empty(),
        "no probe-undelivered or nudge-breaker attention may be raised",
    );
}

#[tokio::test]
async fn grok_weekly_limit_dialog_at_parked_nudge_requeues_without_counting_nudge_failures() {
    let (state, _dir) = test_grok_server();
    let (_ws, work_item_id, run_id, runner) =
        spawn_unpinned_grok_worker(&state, false, true, GROK_WEEKLY_LIMIT_PANE).await;

    dispatch_worker_event_fanout(&state, &grok_stop_event(&run_id)).await;

    assert_provider_limit_requeued(&state, &work_item_id, &run_id);
    assert!(
        !runner.wrote_text() && runner.return_presses() == 0,
        "must not paste nudges or press Return into the limit dialog",
    );

    let successor = state
        .work_db
        .list_ready_executions()
        .unwrap()
        .into_iter()
        .find(|exec| exec.work_item_id == work_item_id)
        .expect("unpinned task must be requeued");
    let allocated = state
        .work_db
        .get_execution_driver_decision(&successor.id)
        .unwrap()
        .and_then(|d| d.driver);
    assert!(
        allocated.is_some() && allocated.as_deref() != Some("grok"),
        "successor must route away from grok, got {allocated:?}",
    );
    let items = state.work_db.list_attention_items(&run_id).unwrap();
    assert!(items.is_empty(), "unexpected attention items: {items:?}");
}

#[tokio::test]
async fn grok_stop_failure_hook_with_weekly_limit_requeues_immediately() {
    let (state, _dir) = test_grok_server();
    let (_ws, work_item_id, run_id, _runner) = spawn_unpinned_grok_worker(&state, true, true, "").await;

    let grok = GrokDriver::default();
    let event = grok
        .normalize_progress_event(&serde_json::json!({
            "hookEventName": "stop_failure",
            "sessionId": "grok-sess",
            "error": "rate_limit",
            "errorDetails": "You hit your weekly limit.",
        }))
        .unwrap();
    let incoming =
        boss_engine_runtime::events_socket::IncomingHookEvent::resolve(&grok, event, Some(run_id.clone()), None, None);
    dispatch_worker_event_fanout(&state, &incoming).await;

    assert_provider_limit_requeued(&state, &work_item_id, &run_id);

    let successor = state
        .work_db
        .list_ready_executions()
        .unwrap()
        .into_iter()
        .find(|exec| exec.work_item_id == work_item_id)
        .expect("unpinned task must be requeued");
    let allocated = state
        .work_db
        .get_execution_driver_decision(&successor.id)
        .unwrap()
        .and_then(|d| d.driver);
    assert!(
        allocated.is_some() && allocated.as_deref() != Some("grok"),
        "successor must route away from grok, got {allocated:?}",
    );
}

#[tokio::test(start_paused = true)]
async fn grok_weekly_limit_dialog_appearing_after_prompt_submission_requeues_without_return_retries() {
    let (state, _dir) = test_grok_server();
    let (_ws, work_item_id, run_id, runner) =
        spawn_unpinned_grok_worker(&state, false, false, GROK_IDLE_PANE_WITH_LIMIT_IN_SCROLLBACK).await;

    // Simulate Grok accepting the initial paste+Return at its normal composer
    // and then immediately drawing the weekly-limit modal instead of starting a turn.
    let state_for_hook = state.clone();
    let post_submit_runner =
        Arc::new(RecordingPaneRunner::alive("Python", "boss-grok-limit").capture_text(GROK_WEEKLY_LIMIT_PANE));
    let post_submit_for_hook = post_submit_runner.clone();
    runner.set_on_text_write(move || {
        state_for_hook.set_delivery_tmux(tmux_with_runner(post_submit_for_hook.clone()));
    });

    dispatch_worker_event_fanout(&state, &grok_stop_event(&run_id)).await;
    assert!(
        runner.wrote_text(),
        "initial prompt submission at idle composer proceeds"
    );

    // Advance past the first parked turn-start confirm window (30s): the
    // diagnostics capture sees the new limit dialog and requeues before
    // pressing any Return retry into the modal.
    tokio::time::sleep(Duration::from_secs(35)).await;

    assert_provider_limit_requeued(&state, &work_item_id, &run_id);
    assert_eq!(
        post_submit_runner.return_presses(),
        0,
        "must not press Return retries into the newly opened weekly-limit dialog",
    );

    let successor = state
        .work_db
        .list_ready_executions()
        .unwrap()
        .into_iter()
        .find(|exec| exec.work_item_id == work_item_id)
        .expect("unpinned task must be requeued");
    let allocated = state
        .work_db
        .get_execution_driver_decision(&successor.id)
        .unwrap()
        .and_then(|d| d.driver);
    assert!(
        allocated.is_some() && allocated.as_deref() != Some("grok"),
        "successor must route away from grok, got {allocated:?}",
    );
    let items = state.work_db.list_attention_items(&run_id).unwrap();
    assert!(
        items
            .iter()
            .all(|item| item.kind != NUDGE_BREAKER_ATTENTION_KIND && item.kind != "probe_undelivered"),
        "no probe or nudge failure attention may be filed: {items:?}",
    );
}

#[tokio::test(start_paused = true)]
async fn grok_ordinary_delivery_failure_with_quota_available_and_scrollback_mention_still_fails_at_cap() {
    let (state, _dir) = test_grok_server();
    let (_ws, work_item_id, run_id, runner) =
        spawn_unpinned_grok_worker(&state, false, false, GROK_IDLE_PANE_WITH_LIMIT_IN_SCROLLBACK).await;

    dispatch_worker_event_fanout(&state, &grok_stop_event(&run_id)).await;
    assert!(runner.wrote_text(), "normal composer must accept the nudge write");

    let one_window = Duration::from_secs(95);
    for attempt in 1..=3 {
        tokio::time::sleep(one_window).await;
        let outcome = state.completion_handler.recheck_background_nudge(&run_id).await;
        if attempt < 3 {
            tokio::time::sleep(Duration::from_secs(5)).await;
        } else {
            assert!(
                matches!(outcome, Some(boss_engine_completion::StopOutcome::NudgeBreakerParked { ref reason })
                    if reason.contains("auto-nudge delivery failed 3 times in a row")),
                "expected delivery failure after 3 unanswered nudges, got {outcome:?}",
            );
        }
    }

    assert_eq!(
        state.work_db.get_execution(&run_id).unwrap().status,
        ExecutionStatus::Failed
    );
    assert!(
        state
            .work_db
            .list_ready_executions()
            .unwrap()
            .into_iter()
            .all(|exec| exec.work_item_id != work_item_id),
        "ordinary delivery failure with quota available must not requeue",
    );
    assert!(
        state
            .work_db
            .list_attention_items(&run_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "nudge breaker attention must be filed on genuine delivery failure",
    );
}

#[tokio::test]
async fn kill_switch_off_leaves_grok_pane_dialog_on_ordinary_nudge_path() {
    let (state, _dir) = test_grok_server();
    state
        .feature_flags
        .set(boss_feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG, false)
        .unwrap();
    let (_ws, work_item_id, run_id, runner) =
        spawn_unpinned_grok_worker(&state, false, true, GROK_WEEKLY_LIMIT_PANE).await;

    dispatch_worker_event_fanout(&state, &grok_stop_event(&run_id)).await;

    assert!(
        runner.wrote_text(),
        "with kill switch off, ordinary parked-nudge delivery must run"
    );
    let exec = state.work_db.get_execution(&run_id).unwrap();
    assert_ne!(exec.status, ExecutionStatus::Orphaned);
    assert!(
        state
            .work_db
            .list_ready_executions()
            .unwrap()
            .into_iter()
            .all(|e| e.work_item_id != work_item_id),
        "with kill switch off, pane dialog must not requeue"
    );
}

#[tokio::test]
async fn kill_switch_off_leaves_grok_stop_failure_on_ordinary_event_path() {
    let (state, _dir) = test_grok_server();
    state
        .feature_flags
        .set(boss_feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG, false)
        .unwrap();
    let (_ws, work_item_id, run_id, _runner) = spawn_unpinned_grok_worker(&state, true, true, "").await;

    let grok = GrokDriver::default();
    let event = grok
        .normalize_progress_event(&serde_json::json!({
            "hookEventName": "stop_failure",
            "sessionId": "grok-sess",
            "error": "rate_limit",
            "errorDetails": "You hit your weekly limit.",
        }))
        .unwrap();
    let incoming =
        boss_engine_runtime::events_socket::IncomingHookEvent::resolve(&grok, event, Some(run_id.clone()), None, None);
    dispatch_worker_event_fanout(&state, &incoming).await;

    let exec = state.work_db.get_execution(&run_id).unwrap();
    assert!(
        exec.status.is_live(),
        "with kill switch off, StopFailure must not requeue execution (got {:?})",
        exec.status
    );
    assert!(
        state
            .work_db
            .list_ready_executions()
            .unwrap()
            .into_iter()
            .all(|e| e.work_item_id != work_item_id),
        "with kill switch off, StopFailure must not create a ready successor"
    );
}
