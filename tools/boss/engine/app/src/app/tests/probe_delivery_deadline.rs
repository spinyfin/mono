//! Exercise the shared pane delivery path with the real driver contracts.
use super::probe_interrupt::{dispatch_for, park_once_interrupted, sole_response, tmux_hosted};
use super::tmux_stub::RecordingPaneRunner;
use super::*;
use crate::app::probes::ProbeOrigin;
use boss_protocol::{ProbeResumeEvidence, WorkerEvent};

fn tool_boundary(run: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PostToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
            tool_response: serde_json::json!({}),
        },
        Some(run.into()),
        None,
    )
}

pub(super) async fn confirm_after_return(
    server: &Arc<ServerState>,
    runner: &RecordingPaneRunner,
    run: &str,
    probe: &str,
) {
    for _ in 0..4000 {
        if runner.return_presses() > 0 {
            dispatch_live_worker_state(
                server,
                &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                    WorkerEvent::UserPromptSubmit {
                        session_id: "test-sess".into(),
                        prompt: runner.last_paste(),
                    },
                    Some(run.into()),
                    None,
                ),
            )
            .await;
        }
        if server.probe_lifecycle_state(probe) == Some(ProbeDeliveryState::Consumed) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("probe was never submitted: {:?}", server.probe_record(probe));
}

#[tokio::test]
async fn boundary_dispatch_preserves_interrupt_contract_for_pane_drivers() {
    for driver in ["agy", "agy-3p", "claude", "codex", "grok"] {
        let (server, _dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, 3, Some(driver));
        let runner = tmux_hosted(&server, &run, 3);
        let probe = server.queue_probe_resolving_worker_signal(run.clone(), "re-read the plan".into(), false, true);
        let parker = park_once_interrupted(&server, &runner, 3);

        // Force the tool-boundary path to claim before the RPC's interrupt path.
        // Previously this wrote straight into agy's input queue without Escape.
        assert_eq!(
            dispatch_probe_on_post_tool_use(&server, &tool_boundary(&run)).await,
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
            "{driver}",
        );
        confirm_after_return(&server, &runner, &run, &probe).await;
        parker.await.unwrap();
        let calls = runner.calls();
        let escape = calls
            .iter()
            .position(|c| c.last().is_some_and(|v| v == "Escape"))
            .unwrap();
        let text = calls.iter().position(|c| c.iter().any(|v| v == "load-buffer")).unwrap();
        assert!(escape < text, "{driver}: {calls:?}");
        assert_eq!(runner.escape_presses(), 1, "{driver}");
        assert_eq!(runner.text_writes().len(), 1, "{driver}");
        let record = server.probe_record(&probe).unwrap();
        assert_eq!(record.submitted, Some(true));
        assert_eq!(record.resumed, Some(ProbeResumeEvidence::Confirmed));
    }
}

#[tokio::test]
async fn an_agy_nudge_queued_while_parked_keeps_its_policy_when_the_worker_resumes() {
    let (server, _dir) = test_server_state();
    let run = register_idle_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);
    let probe = server.queue_engine_probe(run.clone(), "check progress".into(), ProbeOrigin::AutoNudge);
    let boundary = tool_boundary(&run);
    server.live_worker_states.apply_event(3, &boundary.event);
    let parker = park_once_interrupted(&server, &runner, 3);
    assert_eq!(
        dispatch_probe_on_post_tool_use(&server, &boundary).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
    );
    confirm_after_return(&server, &runner, &run, &probe).await;
    parker.await.unwrap();
    assert_eq!(runner.escape_presses(), 1);
    assert_eq!(runner.text_writes().len(), 1);
    assert_eq!(server.probe_lifecycle_state(&probe), Some(ProbeDeliveryState::Consumed));
}

#[tokio::test(start_paused = true)]
async fn agy_buffered_probe_expires_and_later_interrupting_probe_drains() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);
    let watch = make_session_sink();
    server
        .topic_broker
        .register_session("deadline-watch", watch.clone())
        .await;
    server
        .topic_broker
        .subscribe("deadline-watch", &[probe_topic(&run)])
        .await;
    let first = server.queue_probe(run.clone(), "older instruction".into(), false);
    server.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    server.mark_in_flight_probe_awaiting_turn_start(&run, &first, "older instruction");
    server.set_probe_lifecycle(&first, ProbeDeliveryState::Buffered);
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT - Duration::from_secs(1)).await;
    let later = server.queue_probe_resolving_worker_signal(run.clone(), "new instruction".into(), false, true);
    assert_eq!(
        dispatch_probe_now(&server, &run).await,
        ProbeDispatchOutcome::AlreadyInFlight
    );
    let parker = park_once_interrupted(&server, &runner, 3);
    tokio::time::advance(Duration::from_secs(2)).await;
    confirm_after_return(&server, &runner, &run, &later).await;
    parker.await.unwrap();
    let expired = server.probe_record(&first).unwrap();
    assert_eq!(expired.state, ProbeDeliveryState::Undeliverable);
    assert!(expired.state.is_terminal());
    assert!(!expired.state.is_delivered());
    assert!(!expired.state.is_safe_to_reissue());
    assert!(expired.detail.unwrap().contains("300s"));
    assert_eq!(runner.text_writes().len(), 1);
    assert!(runner.last_paste().contains("new instruction"));
    assert!(!runner.last_paste().contains("older instruction"));

    let sink = make_session_sink();
    executions::handle_probe_status(
        dispatch_for(&server, &sink),
        FrontendRequest::ProbeStatus {
            probe_id: first.clone(),
        },
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::ProbeStatusResult { state, detail, .. } => {
            assert_eq!(state, ProbeDeliveryState::Undeliverable);
            assert!(detail.unwrap().contains("deadline exceeded"));
        }
        other => panic!("unexpected status: {other:?}"),
    }
    let pushed = tokio::time::timeout(Duration::from_secs(2), watch.next())
        .await
        .unwrap()
        .unwrap();
    match pushed.payload {
        FrontendEvent::ProbeDeliveryEscalated { probe_id, reason, .. } => {
            assert_eq!(probe_id, first);
            assert!(reason.contains("deadline exceeded"));
        }
        other => panic!("missing expiry notification: {other:?}"),
    }
    let attentions = server.work_db.list_attention_items(&run).unwrap();
    assert!(
        attentions
            .iter()
            .any(|item| item.body_markdown.contains(&first) && item.body_markdown.contains("deadline exceeded"))
    );
    // Late transport bookkeeping must not resurrect an expired message.
    server.set_probe_lifecycle(&first, ProbeDeliveryState::Buffered);
    assert_eq!(
        server.probe_lifecycle_state(&first),
        Some(ProbeDeliveryState::Undeliverable)
    );
}

#[tokio::test(start_paused = true)]
async fn queued_probe_expires_without_a_worker_boundary() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let probe = server.queue_probe(run.clone(), "waiting".into(), false);
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT).await;
    for _ in 0..100 {
        if server.probe_lifecycle_state(&probe) == Some(ProbeDeliveryState::Undeliverable) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.probe_lifecycle_state(&probe),
        Some(ProbeDeliveryState::Undeliverable)
    );
    assert_eq!(server.pending_probe_count(&run), 0);
    assert!(!server.has_in_flight_probe(&run));
}

#[tokio::test]
async fn confirmed_model_receipt_is_not_expired() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let probe = server.queue_probe(run.clone(), "received".into(), false);
    server.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    server.set_probe_lifecycle(&probe, ProbeDeliveryState::Consumed);
    server.set_probe_submission(&probe, true, Some(ProbeResumeEvidence::Confirmed));
    assert!(!server.expire_probe_delivery(&run, &probe).await);
    assert_eq!(server.in_flight_probe_id(&run), Some(probe));
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_a_stuck_write_before_releasing_its_claim() {
    let (server, _dir) = test_server_state();
    let run = register_idle_worker_with_driver(&server, 3, Some("agy"));
    tmux_hosted(&server, &run, 3);
    let pause = Arc::new(super::tmux_stub::ProbePause::default());
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .pause_capture(pause.clone()),
    );
    *server.pane_delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));
    let probe = server.queue_probe(run.clone(), "must not write after expiry".into(), false);
    let delivery = {
        let server = server.clone();
        let run = run.clone();
        tokio::spawn(async move { dispatch_probe_now(&server, &run).await })
    };
    pause.entered.notified().await;
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT).await;
    assert_eq!(
        delivery.await.unwrap(),
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Undeliverable)
    );
    assert!(!server.has_in_flight_probe(&run));
    pause.resume.notify_one();
    tokio::task::yield_now().await;
    assert!(!runner.wrote_text(), "the expired transport future must stay cancelled");
    assert_eq!(
        server.probe_lifecycle_state(&probe),
        Some(ProbeDeliveryState::Undeliverable)
    );
}

#[tokio::test(start_paused = true)]
async fn agy_noninterrupting_probe_is_confirmed_only_after_the_next_prompt_starts() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);
    let probe = server.queue_probe(run.clone(), "queued until the turn ends".into(), false);
    assert_eq!(
        dispatch_probe_on_post_tool_use(&server, &tool_boundary(&run)).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Buffered)
    );
    assert_eq!(runner.escape_presses(), 0);
    assert_eq!(runner.return_presses(), 1);
    let stop = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        Some(run.clone()),
        None,
    );
    dispatch_probe_reply_on_stop(&server, &stop).await;
    assert_eq!(server.probe_lifecycle_state(&probe), Some(ProbeDeliveryState::Buffered));
    assert!(
        server.has_in_flight_probe(&run),
        "the old turn did not answer the queued message"
    );
    confirm_after_return(&server, &runner, &run, &probe).await;
    assert_eq!(
        server.probe_record(&probe).unwrap().resumed,
        Some(ProbeResumeEvidence::Confirmed)
    );
    assert_eq!(
        runner.return_presses(),
        1,
        "agy drains its queue; do not submit the text twice"
    );
    dispatch_probe_reply_on_stop(&server, &stop).await;
    assert!(!server.has_in_flight_probe(&run));
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_write_also_expires() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let probe = server.queue_probe(run.clone(), "unconfirmed".into(), false);
    server.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    server.set_probe_lifecycle(&probe, ProbeDeliveryState::Unconfirmed);
    server.set_probe_submission(&probe, true, Some(ProbeResumeEvidence::Unconfirmed));
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT).await;
    for _ in 0..100 {
        if server.probe_lifecycle_state(&probe) == Some(ProbeDeliveryState::Undeliverable) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.probe_lifecycle_state(&probe),
        Some(ProbeDeliveryState::Undeliverable)
    );
    assert!(!server.has_in_flight_probe(&run));
}
