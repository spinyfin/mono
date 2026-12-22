use super::*;
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};

#[tokio::test]
async fn failed_stop_does_not_cancel_an_autonomous_turn_that_started_before_reconnect() {
    failed_stop_turn_rollover(false).await;
}

#[tokio::test]
async fn runtime_rollback_restores_legacy_cancel_replay_without_restarting_service() {
    failed_stop_turn_rollover(true).await;
}

async fn failed_stop_turn_rollover(disable_at_failure: bool) {
    let dir = tempfile::tempdir().unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let mut records = session_established_records(SESSION);
    records[1].line = records[1].line.replace("claude-agent-acp", "codex-acp");
    let host = Arc::new(MockHost::start(dir.path(), generation.wire_path(), records, false));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let enabled = Arc::new(AtomicBool::new(true));
    let gate = enabled.clone();
    let hook = WriteHook::new({
        let host = host.clone();
        let writes = writes.clone();
        move |line| {
            if !line.contains("session/cancel") {
                return true;
            }
            let mut writes = writes.lock().unwrap();
            writes.push(line.to_owned());
            if writes.len() == 1 {
                // The old answer finishes and a new autonomous turn starts
                // while Stop's socket write fails. Both are replayed at takeover.
                host.append_wire(Direction::FromAgent, prompt_response(3, "end_turn"));
                host.append_wire(
                    Direction::FromAgent,
                    update(json!({
                        "sessionUpdate": "session_info_update",
                        "_meta": {"codex": {"activeTurnId": "new-turn", "threadStatus": {"type": "active"}}}
                    })),
                );
                if disable_at_failure {
                    enabled.store(false, Ordering::SeqCst);
                }
                return false;
            }
            true
        }
    });
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            write_hook: Some(hook),
            cancellation_gate: boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
                gate.load(Ordering::SeqCst)
            }),
            ..tuning()
        },
    })
    .await
    .unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("first".into(), "first".into())
        .await
        .unwrap();
    host.wait_for_prompt_count(1).await;
    wait_fetch(&service, "original prompt", |f| {
        f.state.phase == CoordinatorChatConnectionPhase::Working
    })
    .await;
    assert!(service.cancel().await.unwrap().cancelled_turn);
    wait_live(&service).await;
    let next = wait_fetch(&service, "replacement turn", |f| turns_ended(f) == 1).await;
    assert_eq!(next.state.phase, CoordinatorChatConnectionPhase::Working);
    if disable_at_failure {
        assert_eq!(
            writes.lock().unwrap().len(),
            2,
            "runtime rollback restores unscoped replay"
        );
    } else {
        assert_eq!(
            writes.lock().unwrap().len(),
            1,
            "a stale Stop must never reach the new turn"
        );
        assert!(!next.state.cancel_requested);
    }
    service.shutdown().await;
}

#[tokio::test]
async fn stop_retries_only_when_the_same_turn_has_no_cancel_in_the_journal() {
    for journalled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
        let host = Arc::new(MockHost::start(
            dir.path(),
            generation.wire_path(),
            session_established_records(SESSION),
            false,
        ));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = WriteHook::new({
            let host = host.clone();
            let attempts = attempts.clone();
            move |line| {
                if line.contains("session/cancel") && attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    if journalled {
                        host.append_wire(Direction::ToAgent, line.to_owned());
                    }
                    return false;
                }
                true
            }
        });
        let service = ChatService::start(ServiceConfig {
            generation,
            endpoint: HostEndpoint {
                socket_path: host.socket_path.clone(),
                peer_pid: std::process::id() as i32,
            },
            redactor: CredentialRedactor::new(CREDENTIAL),
            tuning: ServiceTuning {
                write_hook: Some(hook),
                ..tuning()
            },
        })
        .await
        .unwrap();
        wait_live(&service).await;
        service
            .send_operator_message("working".into(), "working".into())
            .await
            .unwrap();
        let prompts = host.wait_for_prompt_count(1).await;
        wait_fetch(&service, "working", |f| {
            f.state.phase == CoordinatorChatConnectionPhase::Working
        })
        .await;
        assert!(service.cancel().await.unwrap().cancelled_turn);
        wait_live(&service).await;
        wait_fetch(&service, "Stop observed", |f| f.state.cancel_requested).await;
        assert_eq!(attempts.load(Ordering::SeqCst), if journalled { 1 } else { 2 });
        host.finish_prompt_with(
            prompts[0].0,
            json!({"jsonrpc":"2.0","id":prompts[0].0,"result":{"stopReason":"cancelled"}}),
        );
        let done = wait_fetch(&service, "cancelled", |f| turns_ended(f) == 1).await;
        assert_eq!(done.state.phase, CoordinatorChatConnectionPhase::Idle);
        service.shutdown().await;
    }
}

#[tokio::test]
async fn unrequested_cancellation_and_transport_error_keep_partial_text_and_actual_outcome() {
    for (response, reason) in [
        (prompt_response(3, "cancelled"), "cancelled"),
        (
            rpc(json!({"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"app-server connection lost"}})),
            "error",
        ),
    ] {
        let mut script = session_setup();
        script.extend([
            expects(prompt_request(3, "work")),
            says(chunk("Partial answer")),
            says(response),
            expects("never sent".into()),
        ]);
        let harness = Harness::start(&script, &[]).await;
        harness.establish_session().await;
        let service = harness.start_service().await;
        wait_live(&service).await;
        service
            .send_operator_message("work".into(), "work".into())
            .await
            .unwrap();
        let done = wait_fetch(&service, "terminal response", |f| turns_ended(f) == 1).await;
        assert_eq!(
            texts(&done, CoordinatorChatMessageRole::Coordinator),
            ["Partial answer"]
        );
        assert!(done.items.iter().any(|item| matches!(&item.kind,
            CoordinatorChatItemKind::TurnBoundary(boundary) if boundary.stop_reason.as_deref() == Some(reason))));
        assert!(!done.state.cancel_requested);
        let wire = std::fs::read_to_string(harness.generation.wire_path()).unwrap();
        assert!(!wire.contains("session/cancel"), "terminal status cannot invent a Stop");
        service.shutdown().await;
        let service = harness.start_service().await;
        wait_live(&service).await;
        assert_eq!(
            service.fetch(0).await.unwrap().items,
            done.items,
            "restart preserves partial output and outcome"
        );
        service.shutdown().await;
    }
}
