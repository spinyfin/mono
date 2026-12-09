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

        // Claim through the tool-boundary dispatcher and require it to follow
        // the probe's interrupt policy (Escape before writing) rather than
        // writing straight into the composer.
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
    let probe = server.queue_probe_resolving_worker_signal(run.clone(), "waiting".into(), false, true);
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

#[tokio::test(start_paused = true)]
async fn unverified_post_interrupt_write_stays_non_delivered_and_expires_while_working() {
    use crate::app::probe_interrupt::settle_unconfirmed_write;
    use boss_protocol::ProbeInterruptOutcome;

    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let _runner = tmux_hosted(&server, &run, 3);
    let probe_id = server.queue_probe_resolving_worker_signal(run.clone(), "redirect now".into(), false, true);
    let probe = server
        .try_reserve_specific_probe_for_delivery(&run, &probe_id, None, 0)
        .unwrap();
    server.mark_in_flight_probe_interrupting(&run, &probe_id);
    server.begin_post_interrupt_probe_write(&run, &probe_id);

    let delivery = settle_unconfirmed_write(
        &server,
        &run,
        3,
        &probe,
        "submitted=true; resumed=unconfirmed (no matching prompt hook or transcript yet)",
        ProbeInterruptOutcome::Interrupted,
        1,
    )
    .await;
    server.finish_post_interrupt_probe_write(&run, &probe_id, false);

    assert_eq!(delivery.state, ProbeDeliveryState::Injected);
    assert!(
        !delivery.state.is_delivered(),
        "an unverified post-interrupt write must not report delivered"
    );
    let record = server.probe_record(&probe_id).unwrap();
    assert_eq!(record.submitted, Some(true));
    assert_eq!(record.resumed, Some(ProbeResumeEvidence::Unconfirmed));

    // Keep the pane Working past the delivery deadline: the parked-delivery
    // watch extends its own Return timer while busy, so the deadline watcher
    // must expire this unverified write and release the slot.
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT + Duration::from_secs(1)).await;
    for _ in 0..100 {
        if server.probe_lifecycle_state(&probe_id) == Some(ProbeDeliveryState::Undeliverable) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.probe_lifecycle_state(&probe_id),
        Some(ProbeDeliveryState::Undeliverable),
        "unverified post-interrupt write must expire when no receipt arrives"
    );
    assert!(
        !server.has_in_flight_probe(&run),
        "expiry must release the delivery slot"
    );
}

#[tokio::test(start_paused = true)]
async fn probe_queued_shortly_after_stuck_delivery_gets_fresh_budget_and_reaches_consumed() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);

    let first = server.queue_probe(run.clone(), "stuck buffered".into(), false);
    server.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    server.mark_in_flight_probe_awaiting_turn_start(&run, &first, "stuck buffered");
    server.set_probe_lifecycle(&first, ProbeDeliveryState::Buffered);

    // Queue the second probe only 10 seconds after the stuck one.
    tokio::time::advance(Duration::from_secs(10)).await;
    let later = server.queue_probe_resolving_worker_signal(run.clone(), "follow-up".into(), false, true);

    // Advance past the first probe's 5-minute deadline so it expires and
    // releases the slot. Even if the worker takes 20 seconds to settle (past
    // `later`'s original acceptance + 5m mark), `later` has a fresh delivery
    // budget and reaches Consumed.
    let parker = {
        let server = server.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            loop {
                if runner.escape_presses() > 0 {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    server.live_worker_states.apply_event(
                        3,
                        &WorkerEvent::Stop {
                            session_id: "test-sess".into(),
                            stop_hook_active: false,
                            stop_reason: boss_protocol::StopReason::Completed,
                        },
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT - Duration::from_secs(9)).await;
    // Wait past `later`'s original acceptance + 5m mark (10s after `first`
    // expired) before confirming the prompt, proving `later`'s deadline was
    // refreshed on reservation.
    for _ in 0..400 {
        if runner.return_presses() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(runner.return_presses() > 0, "later probe should have been written");
    tokio::time::advance(Duration::from_secs(15)).await;
    confirm_after_return(&server, &runner, &run, &later).await;
    parker.await.unwrap();

    assert_eq!(
        server.probe_lifecycle_state(&first),
        Some(ProbeDeliveryState::Undeliverable)
    );
    assert_eq!(server.probe_lifecycle_state(&later), Some(ProbeDeliveryState::Consumed));
}

#[tokio::test(start_paused = true)]
async fn requested_interrupting_probe_displaces_buffered_notice_on_agy() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);

    // Queue a non-interrupting task-update notice and dispatch it mid-turn so
    // it sits Buffered in agy's input queue.
    let edit = crate::app::task_update_notice::TaskEdit {
        from: crate::app::task_update_notice::TaskSpec {
            name: "task".into(),
            description: "old".into(),
        },
        to: crate::app::task_update_notice::TaskSpec {
            name: "task".into(),
            description: "new".into(),
        },
    };
    let Some(crate::app::probes::TaskUpdateQueued::Queued(notice_id)) =
        server.queue_task_update_probe(&run, edit, true)
    else {
        panic!("expected task-update notice to queue");
    };
    assert_eq!(
        dispatch_probe_on_post_tool_use(&server, &tool_boundary(&run)).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Buffered),
    );
    assert_eq!(runner.escape_presses(), 0);
    assert_eq!(server.in_flight_probe_id(&run), Some(notice_id.clone()));

    let notice_text = runner.last_paste();
    // A requested interrupting probe must proceed immediately instead of
    // waiting up to 5 minutes for the buffered notice to expire.
    let parker = park_once_interrupted(&server, &runner, 3);
    let confirmer = {
        let server = server.clone();
        let runner = runner.clone();
        let run = run.clone();
        tokio::spawn(async move {
            for _ in 0..4000 {
                if runner.text_writes().len() >= 2 && runner.return_presses() >= 2 {
                    // Model a queued notice surviving Escape and starting before
                    // the urgent prompt: this must not confirm the urgent write.
                    dispatch_live_worker_state(
                        &server,
                        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                            WorkerEvent::UserPromptSubmit {
                                session_id: "test-sess".into(),
                                prompt: notice_text.clone(),
                            },
                            Some(run.clone()),
                            None,
                        ),
                    )
                    .await;
                    let notice_stop = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                        WorkerEvent::Stop {
                            session_id: "test-sess".into(),
                            stop_hook_active: false,
                            stop_reason: boss_protocol::StopReason::Completed,
                        },
                        Some(run.clone()),
                        None,
                    );
                    dispatch_live_worker_state(&server, &notice_stop).await;
                    dispatch_probe_reply_on_stop(&server, &notice_stop).await;
                    let urgent = server.in_flight_probe_id(&run).unwrap();
                    assert!(!server.probe_lifecycle_state(&urgent).unwrap().is_delivered());
                    dispatch_live_worker_state(
                        &server,
                        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                            WorkerEvent::UserPromptSubmit {
                                session_id: "test-sess".into(),
                                prompt: runner.last_paste(),
                            },
                            Some(run.clone()),
                            None,
                        ),
                    )
                    .await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            panic!("interrupting probe write never landed");
        })
    };

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server, &sink),
        FrontendRequest::ProbeRun {
            run_id: run.clone(),
            text: "stop and check the failing build".into(),
            urgent: false,
            interrupt: true,
        },
    )
    .await;
    parker.await.unwrap();
    confirmer.await.unwrap();

    let urgent_probe_id = match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            probe_id,
            state,
            interrupt,
            ..
        } => {
            assert_eq!(state, ProbeDeliveryState::Consumed);
            assert_eq!(interrupt, boss_protocol::ProbeInterruptOutcome::Interrupted);
            probe_id
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    };
    assert_eq!(runner.escape_presses(), 1);
    let notice_record = server.probe_record(&notice_id).unwrap();
    assert_eq!(
        notice_record.state,
        ProbeDeliveryState::Unconfirmed,
        "displaced buffered notice must not be marked delivered without evidence"
    );
    assert!(!notice_record.state.is_delivered());
    assert_eq!(
        notice_record.displaced_by_probe.as_deref(),
        Some(urgent_probe_id.as_str())
    );

    // The displacement is the notice's final outcome: its deadline passing
    // must not restate it or surface it again.
    let attentions = server.work_db.list_attention_items(&run).unwrap().len();
    tokio::time::advance(super::super::probe_deadline::PROBE_MAX_DELIVERY_LIFETIME + Duration::from_secs(1)).await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(!server.expire_probe_delivery(&run, &notice_id).await);
    let expired_record = server.probe_record(&notice_id).unwrap();
    assert_eq!(expired_record.state, ProbeDeliveryState::Unconfirmed);
    assert_eq!(expired_record.detail, notice_record.detail);
    assert_eq!(server.work_db.list_attention_items(&run).unwrap().len(), attentions);
}

#[tokio::test(start_paused = true)]
async fn tight_deadline_skips_escape_and_post_escape_write_gets_its_own_budget() {
    use boss_protocol::ProbeInterruptOutcome;

    // Part A: insufficient budget before Escape refuses to interrupt and
    // expires without sending Escape or text.
    {
        let (server, _dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, 3, Some("claude"));
        let runner = tmux_hosted(&server, &run, 3);
        let probe_id = server.queue_probe_resolving_worker_signal(run.clone(), "too late".into(), false, true);
        let mut probe = server
            .try_reserve_specific_probe_for_delivery(&run, &probe_id, None, 0)
            .unwrap();
        probe.deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        let delivery =
            super::super::probe_interrupt::deliver_reserved_probe_interrupting(&server, &run, 3, probe).await;
        assert_eq!(delivery.state, ProbeDeliveryState::Undeliverable);
        assert_eq!(delivery.interrupt, ProbeInterruptOutcome::DeadlineExceeded);
        assert_eq!(
            runner.escape_presses(),
            0,
            "must not send Escape when budget is too small"
        );
        assert!(!runner.wrote_text());
        assert!(!server.has_in_flight_probe(&run));
    }

    // Part B: once Escape has interrupted the turn right near the original
    // deadline, the write phase gets its own bounded budget and delivers.
    {
        let (server, _dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, 3, Some("claude"));
        let runner = tmux_hosted(&server, &run, 3);
        let probe_id =
            server.queue_probe_resolving_worker_signal(run.clone(), "deliver after escape".into(), false, true);
        let mut probe = server
            .try_reserve_specific_probe_for_delivery(&run, &probe_id, None, 0)
            .unwrap();
        let confirm_window = server.interrupt_plan_for_run(&run).unwrap().confirm_window;
        probe.deadline = tokio::time::Instant::now()
            + server.interrupt_plan_for_run(&run).unwrap().worst_case_duration()
            + Duration::from_secs(2);

        let parker = {
            let server = server.clone();
            let runner = runner.clone();
            tokio::spawn(async move {
                while runner.escape_presses() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // Let the turn end right near the original deadline.
                tokio::time::sleep(confirm_window - Duration::from_millis(100)).await;
                server.live_worker_states.apply_event(
                    3,
                    &WorkerEvent::Stop {
                        session_id: "test-sess".into(),
                        stop_hook_active: false,
                        stop_reason: boss_protocol::StopReason::Completed,
                    },
                );
            })
        };
        let confirmer = {
            let server = server.clone();
            let runner = runner.clone();
            let run = run.clone();
            tokio::spawn(async move {
                while runner.return_presses() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // Confirm 1s after the write (past the original probe.deadline,
                // well within POST_INTERRUPT_WRITE_BUDGET).
                tokio::time::sleep(Duration::from_secs(1)).await;
                dispatch_live_worker_state(
                    &server,
                    &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                        WorkerEvent::UserPromptSubmit {
                            session_id: "test-sess".into(),
                            prompt: runner.last_paste(),
                        },
                        Some(run),
                        None,
                    ),
                )
                .await;
            })
        };

        let delivery =
            super::super::probe_interrupt::deliver_reserved_probe_interrupting(&server, &run, 3, probe).await;
        parker.await.unwrap();
        confirmer.await.unwrap();
        assert_eq!(delivery.interrupt, ProbeInterruptOutcome::Interrupted);
        assert_eq!(delivery.state, ProbeDeliveryState::Consumed);
        assert_eq!(runner.escape_presses(), 1);
        assert_eq!(runner.text_writes().len(), 1);
    }

    // Part C: a post-Escape write that is genuinely stuck still expires at
    // POST_INTERRUPT_WRITE_BUDGET and releases the claim.
    {
        let (server, _dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, 3, Some("claude"));
        tmux_hosted(&server, &run, 3);
        let pause = Arc::new(super::tmux_stub::ProbePause::default());
        let runner = Arc::new(
            RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
                .pause_capture(pause.clone()),
        );
        *server.pane_delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));
        let probe_id = server.queue_probe_resolving_worker_signal(run.clone(), "stuck write".into(), false, true);
        let mut probe = server
            .try_reserve_specific_probe_for_delivery(&run, &probe_id, None, 0)
            .unwrap();
        probe.deadline = tokio::time::Instant::now()
            + server.interrupt_plan_for_run(&run).unwrap().worst_case_duration()
            + Duration::from_secs(2);
        let parker = park_once_interrupted(&server, &runner, 3);
        let delivery_task = {
            let server = server.clone();
            let run = run.clone();
            tokio::spawn(async move {
                super::super::probe_interrupt::deliver_reserved_probe_interrupting(&server, &run, 3, probe).await
            })
        };
        // First capture is the blocking-dialog guard before Escape: let it pass
        // so Escape is sent and the worker parks.
        pause.entered.notified().await;
        pause.resume.notify_one();
        parker.await.unwrap();
        // Next capture is inside the post-Escape write: keep it paused past the
        // write budget so the bounded write timeout fires and releases the claim.
        pause.entered.notified().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert!(!delivery_task.is_finished());
        assert!(server.has_in_flight_probe(&run));
        tokio::time::advance(Duration::from_secs(2)).await;
        let delivery = delivery_task.await.unwrap();
        assert_eq!(delivery.state, ProbeDeliveryState::Undeliverable);
        assert!(!server.has_in_flight_probe(&run));
        pause.resume.notify_one();
    }
}

#[tokio::test(start_paused = true)]
async fn non_interrupting_probe_survives_long_turn_on_boundary_driver_and_still_bounds_wait() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("grok"));
    let runner = tmux_hosted(&server, &run, 3);

    // A non-interrupting probe on a boundary-only driver (grok) must survive a
    // turn longer than the 5-minute interrupting budget and deliver at Stop.
    let probe = server.queue_probe(run.clone(), "wait for next turn boundary".into(), false);
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT + Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        server.probe_lifecycle_state(&probe),
        Some(ProbeDeliveryState::Queued),
        "non-interrupting probe must not expire during a 6-minute turn before any delivery opportunity"
    );

    let stop = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        Some(run.clone()),
        None,
    );
    server.live_worker_states.apply_event(3, &stop.event);
    assert_eq!(
        dispatch_probe_on_stop(&server, &stop).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
    );
    confirm_after_return(&server, &runner, &run, &probe).await;
    assert_eq!(server.probe_lifecycle_state(&probe), Some(ProbeDeliveryState::Consumed));

    // Without any turn boundary, a non-interrupting probe is still bounded and
    // expires to Undeliverable at NON_INTERRUPTING_QUEUE_TIMEOUT.
    let (server2, _dir2) = test_server_state();
    let run2 = register_working_worker_with_driver(&server2, 4, Some("grok"));
    let bounded = server2.queue_probe(run2.clone(), "never gets a boundary".into(), false);
    tokio::time::advance(super::super::probe_deadline::NON_INTERRUPTING_QUEUE_TIMEOUT).await;
    for _ in 0..100 {
        if server2.probe_lifecycle_state(&bounded) == Some(ProbeDeliveryState::Undeliverable) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server2.probe_lifecycle_state(&bounded),
        Some(ProbeDeliveryState::Undeliverable)
    );
    assert_eq!(server2.pending_probe_count(&run2), 0);
}

#[tokio::test(start_paused = true)]
async fn busy_agy_send_succeeds_for_an_unconfirmed_written_prompt() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);
    let parker = park_once_interrupted(&server, &runner, 3);
    let (slot, probe) = server
        .send_input_to_worker_with_receipt(&run, "check the build".into())
        .await
        .unwrap();
    parker.await.unwrap();
    assert_eq!(slot, 3);
    let record = server.probe_record(&probe.unwrap()).unwrap();
    assert_eq!(record.state, ProbeDeliveryState::Injected);
    assert_eq!(record.submitted, Some(true));
    assert_eq!(runner.text_writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn buffered_predecessor_cannot_reply_from_the_original_turn() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);
    let path = dir.path().join("original.jsonl");
    std::fs::write(&path, concat!(
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"original answer"}"#,
        "\n",
    )).unwrap();
    let notice = server.queue_probe(run.clone(), "queued notice".into(), false);
    server
        .try_reserve_probe_for_delivery(&run, Some(path.to_string_lossy().into_owned()), 0)
        .unwrap();
    server.mark_in_flight_probe_awaiting_turn_start(&run, &notice, "queued notice");
    server.set_probe_lifecycle(&notice, ProbeDeliveryState::Buffered);
    let urgent = server.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    let probe = server
        .try_reserve_specific_probe_for_delivery(&run, &urgent, None, 0)
        .unwrap();
    // Park between reservation and interruption, without receiving the notice.
    let stop = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        Some(run.clone()),
        None,
    );
    server.live_worker_states.apply_event(3, &stop.event);
    let delivery = super::super::probe_interrupt::deliver_reserved_probe_interrupting(&server, &run, 3, probe).await;
    assert_eq!(delivery.interrupt, boss_protocol::ProbeInterruptOutcome::NotNeeded);
    assert_eq!(runner.escape_presses(), 0);
    dispatch_probe_reply_on_stop(&server, &stop).await;
    assert!(server.take_previous_probe_reply(&run).is_none());
    assert!(!server.commit_previous_probe_reply(&run, &notice));
    assert_eq!(
        server.probe_lifecycle_state(&notice),
        Some(ProbeDeliveryState::Buffered)
    );
}

#[tokio::test(start_paused = true)]
async fn expired_nested_buffered_predecessor_releases_the_slot_for_a_later_probe() {
    let (server, dir) = test_server_state();
    let run = register_idle_worker_with_driver(&server, 3, Some("agy"));
    let runner = tmux_hosted(&server, &run, 3);
    let path = dir.path().join("original.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"original answer"}"#,
            "\n",
        ),
    )
    .unwrap();
    let notice = server.queue_probe(run.clone(), "queued notice".into(), false);
    server
        .try_reserve_probe_for_delivery(&run, Some(path.to_string_lossy().into_owned()), 0)
        .unwrap();
    server.mark_in_flight_probe_awaiting_turn_start(&run, &notice, "queued notice");
    server.set_probe_lifecycle(&notice, ProbeDeliveryState::Buffered);
    let urgent = server.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    server
        .try_reserve_specific_probe_for_delivery(&run, &urgent, None, 0)
        .unwrap();
    // The interrupt is NotNeeded (worker already parked), so the nested
    // notice stays on the claim chain instead of being settled by Escape.
    server.set_probe_lifecycle(&urgent, ProbeDeliveryState::Consumed);
    server.set_probe_submission(&urgent, true, Some(ProbeResumeEvidence::Confirmed));
    assert_eq!(server.in_flight_probe_id(&run), Some(urgent.clone()));
    tokio::time::advance(super::super::probe_deadline::PROBE_DELIVERY_TIMEOUT).await;
    for _ in 0..100 {
        if server.probe_lifecycle_state(&notice) == Some(ProbeDeliveryState::Undeliverable) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.probe_lifecycle_state(&notice),
        Some(ProbeDeliveryState::Undeliverable)
    );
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
    assert!(
        !server.has_in_flight_probe(&run),
        "an expired nested notice must not return as the run's top claim"
    );
    let later = server.queue_probe_resolving_worker_signal(run.clone(), "follow-up".into(), false, true);
    assert_eq!(
        dispatch_probe_now(&server, &run).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
    );
    confirm_after_return(&server, &runner, &run, &later).await;
    assert_eq!(server.probe_lifecycle_state(&later), Some(ProbeDeliveryState::Consumed));
}

#[tokio::test(start_paused = true)]
async fn nested_buffered_notice_confirms_from_matching_prompt_evidence() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("agy"));
    tmux_hosted(&server, &run, 3);
    let path = dir.path().join("original.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"original answer"}"#,
            "\n",
        ),
    )
    .unwrap();
    let notice = server.queue_probe(run.clone(), "queued notice".into(), false);
    server
        .try_reserve_probe_for_delivery(&run, Some(path.to_string_lossy().into_owned()), 0)
        .unwrap();
    server.mark_in_flight_probe_awaiting_turn_start(&run, &notice, "queued notice");
    server.set_probe_lifecycle(&notice, ProbeDeliveryState::Buffered);
    let urgent = server.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    server
        .try_reserve_specific_probe_for_delivery(&run, &urgent, None, 0)
        .unwrap();
    dispatch_live_worker_state(
        &server,
        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::UserPromptSubmit {
                session_id: "test-sess".into(),
                prompt: "queued notice".into(),
            },
            Some(run.clone()),
            None,
        ),
    )
    .await;
    assert_eq!(
        server.probe_lifecycle_state(&notice),
        Some(ProbeDeliveryState::Consumed)
    );
    assert!(server.probe_awaiting_turn_start(&run, &urgent) || server.in_flight_probe_id(&run) == Some(urgent));
}

#[tokio::test(start_paused = true)]
async fn slow_pre_escape_capture_rechecks_budget_before_sending_a_key() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("claude"));
    tmux_hosted(&server, &run, 3);
    let pause = Arc::new(super::tmux_stub::ProbePause::default());
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .pause_capture(pause.clone()),
    );
    *server.pane_delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));
    let id = server.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    let mut probe = server
        .try_reserve_specific_probe_for_delivery(&run, &id, None, 0)
        .unwrap();
    let window = server.interrupt_plan_for_run(&run).unwrap().worst_case_duration() + Duration::from_secs(2);
    probe.deadline = tokio::time::Instant::now() + window;
    let task = {
        let server = server.clone();
        let run = run.clone();
        tokio::spawn(async move {
            super::super::probe_interrupt::deliver_reserved_probe_interrupting(&server, &run, 3, probe).await
        })
    };
    pause.entered.notified().await;
    tokio::time::advance(window - Duration::from_millis(100)).await;
    pause.resume.notify_one();
    let result = task.await.unwrap();
    assert_eq!(result.state, ProbeDeliveryState::Undeliverable);
    assert_eq!(runner.escape_presses(), 0);
    assert!(!server.has_in_flight_probe(&run));
}

#[tokio::test(start_paused = true)]
async fn in_flight_escape_transport_and_confirmation_outlive_acceptance_deadline() {
    let (server, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, 3, Some("claude"));
    tmux_hosted(&server, &run, 3);
    let pause = Arc::new(super::tmux_stub::ProbePause::default());
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .pause_interrupt(pause.clone()),
    );
    *server.pane_delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));
    let id = server.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    let mut probe = server
        .try_reserve_specific_probe_for_delivery(&run, &id, None, 0)
        .unwrap();
    let window = server.interrupt_plan_for_run(&run).unwrap().worst_case_duration() + Duration::from_secs(2);
    probe.deadline = tokio::time::Instant::now() + window;
    let task = {
        let server = server.clone();
        let run = run.clone();
        tokio::spawn(async move {
            super::super::probe_interrupt::deliver_reserved_probe_interrupting(&server, &run, 3, probe).await
        })
    };
    pause.entered.notified().await;
    // The key is in flight. Cross the acceptance deadline before its transport
    // acknowledges it, then delay the actual turn-end signal as well.
    tokio::time::advance(window + Duration::from_millis(100)).await;
    assert!(!task.is_finished());
    assert!(server.has_in_flight_probe(&run));
    pause.resume.notify_one();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(200)).await;
    server.live_worker_states.apply_event(
        3,
        &WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Interrupted,
        },
    );
    super::probe_delivery_deadline::confirm_after_return(&server, &runner, &run, &id).await;
    let result = task.await.unwrap();
    assert_eq!(result.interrupt, boss_protocol::ProbeInterruptOutcome::Interrupted);
    assert_eq!(result.state, ProbeDeliveryState::Consumed);
    assert_eq!(runner.text_writes().len(), 1);
}
