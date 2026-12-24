use super::*;

fn setup() -> Vec<String> {
    let mut script = session_setup();
    let mut response: Value = serde_json::from_str(&initialize_response()).unwrap();
    response["result"]["agentInfo"]["name"] = json!("codex-acp");
    response["result"]["_meta"]["steering"] = json!({"supported": true, "acknowledgedInput": true});
    script[1] = says(rpc(response));
    script
}

fn turn_started(id: &str) -> String {
    update(json!({"sessionUpdate":"session_info_update", "_meta":{"codex":{"activeTurnId":id}}}))
}

fn steer(id: i64, text: &str) -> String {
    let mut request: Value = serde_json::from_str(&prompt_request(id, text)).unwrap();
    request["method"] = json!("_session/steering");
    request["params"]["_meta"] = json!({"steering":{
        "idleBehavior":"promptRequired", "expectedTurnId":"copy-turn", "acknowledgeInsertion":true
    }});
    rpc(request)
}

fn receipt(id: i64, inserted: bool) -> String {
    rpc(json!({"jsonrpc":"2.0", "id":id, "result": if inserted {
        json!({"outcome":"injected", "turnId":"copy-turn"})
    } else { json!({"outcome":"promptRequired", "reason":"noRunningTurn"}) }}))
}

async fn send(service: &ChatService, text: &str, id: &str) {
    service.send_operator_message(text.into(), id.into()).await.unwrap();
}

#[tokio::test]
async fn tool_wait_accepts_two_inputs_before_completion_and_reconnect_never_replays_them() {
    let release = rpc(json!({"jsonrpc":"2.0", "id":100, "method":"test/release", "params":{}}));
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "copy and compare")),
        says(turn_started("copy-turn")),
        says(tool_call("copy", "copy and compare")),
        expects(steer(4, "what permissions are needed?")),
        // A controlled tool wait: receipt is withheld across a service restart.
        expects(release.clone()),
        says(receipt(4, true)),
        says(chunk_of("answer", "The destination needs write permission.")),
        // The original work cannot finish until the second input arrives.
        expects(steer(101, "keep verifying afterwards")),
        says(receipt(101, true)),
        says(tool_result("copy", "copied and compared once")),
        says(chunk_of("done", "Verification complete.")),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "copy and compare", "original").await;
    wait_fetch(&service, "the running copy", |f| {
        f.items
            .iter()
            .any(|i| matches!(&i.kind, CoordinatorChatItemKind::ToolCall(_)))
    })
    .await;
    send(&service, "what permissions are needed?", "question").await;
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            let records = boss_agent_host::journal::read_records(std::io::BufReader::new(
                std::fs::File::open(harness.generation.wire_path()).unwrap(),
            ))
            .unwrap();
            if records
                .iter()
                .any(|r| r.dir == Direction::ToAgent && r.line == steer(4, "what permissions are needed?"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        texts(&service.fetch(0).await.unwrap(), CoordinatorChatMessageRole::Operator),
        ["copy and compare"]
    );
    service.shutdown().await;
    let mut raw = RawClient::connect(&harness.socket, 1).await;
    raw.send(&release).await;
    drop(raw);
    let service = harness.start_service().await;
    wait_live(&service).await;
    let answered = wait_fetch(&service, "an answer while the copy remains active", |f| {
        texts(f, CoordinatorChatMessageRole::Operator).contains(&"what permissions are needed?")
            && f.in_progress
                .as_ref()
                .is_some_and(|m| m.text.contains("write permission"))
    })
    .await;
    assert_eq!(turns_ended(&answered), 0);
    assert_eq!(answered.state.phase, CoordinatorChatConnectionPhase::Working);
    // Retrying the app send after reconnect is idempotent.
    send(&service, "what permissions are needed?", "question").await;
    send(&service, "keep verifying afterwards", "second").await;
    let completed = wait_fetch(&service, "original work completed once", |f| turns_ended(f) == 1).await;
    assert_eq!(
        texts(&completed, CoordinatorChatMessageRole::Operator),
        [
            "copy and compare",
            "what permissions are needed?",
            "keep verifying afterwards"
        ]
    );
    assert_eq!(
        texts(&completed, CoordinatorChatMessageRole::Coordinator),
        ["The destination needs write permission.", "Verification complete."]
    );
    service.shutdown().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "keep verifying afterwards", "second").await;
    let replayed = service.fetch(0).await.unwrap();
    assert_eq!(replayed.items, completed.items);
    assert_eq!(turns_ended(&replayed), 1);
    service.shutdown().await;
}

#[tokio::test]
async fn rejected_steering_waits_for_the_original_response_before_starting_one_new_turn() {
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "work")),
        says(turn_started("copy-turn")),
        says(tool_call("work", "still working")),
        expects(steer(4, "question")),
        says(receipt(4, false)),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(5, "question")),
        says(prompt_response(5, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "work", "work").await;
    wait_fetch(&service, "work", |f| f.items.len() >= 2).await;
    send(&service, "question", "question").await;
    let complete = wait_fetch(&service, "both turns", |f| turns_ended(f) == 2).await;
    assert_eq!(
        texts(&complete, CoordinatorChatMessageRole::Operator),
        ["work", "question"]
    );
    service.shutdown().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    assert_eq!(service.fetch(0).await.unwrap().items, complete.items);
    service.shutdown().await;
}

#[tokio::test]
async fn stop_returns_only_input_whose_insertion_was_rejected() {
    for inserted in [false, true] {
        let mut script = setup();
        script.extend([
            expects(prompt_request(3, "work")),
            says(turn_started("copy-turn")),
            says(tool_call("work", "waiting")),
            expects(steer(4, "question")),
            expects(cancel_notification()),
            says(prompt_response(3, "cancelled")),
            says(receipt(4, inserted)),
            expects(prompt_request(5, "engine followup")),
            says(prompt_response(5, "end_turn")),
            expects(prompt_request(999, "never sent")),
        ]);
        let harness = Harness::start(&script, &[]).await;
        harness.establish_session().await;
        let service = harness.start_service().await;
        wait_live(&service).await;
        send(&service, "work", "work").await;
        // Session notices and the prompt echo can satisfy an item count before
        // the native turn identity arrives. Stop must race a dispatched steer,
        // not an input still queued behind an engine prompt.
        wait_fetch(&service, "native turn and waiting tool", |f| {
            f.items.iter().any(|item| {
                matches!(&item.kind,
                CoordinatorChatItemKind::ToolCall(tool) if tool.tool_call_id == "work")
            })
        })
        .await;
        send(&service, "question", "question").await;
        service.queue_engine_prompt("engine followup".into()).await.unwrap();
        let stopped = tokio::time::timeout(STEP_TIMEOUT, service.cancel())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stopped
                .returned_to_composer
                .iter()
                .map(|draft| draft.text.as_str())
                .collect::<Vec<_>>(),
            if inserted { vec![] } else { vec!["question"] }
        );
        wait_fetch(&service, "cancelled turn and preserved engine followup", |f| {
            turns_ended(f) == 2
        })
        .await;
        service.shutdown().await;
        if inserted {
            let service = harness.start_service().await;
            wait_live(&service).await;
            send(&service, "question", "question").await;
            assert_eq!(
                texts(&service.fetch(0).await.unwrap(), CoordinatorChatMessageRole::Operator),
                ["work", "question"]
            );
            service.shutdown().await;
        }
    }
}

#[tokio::test]
async fn queue_intent_runtime_switch_old_adapters_commands_and_other_drivers_keep_separate_turns() {
    for mode in ["queue", "disabled", "unsupported", "claude", "command"] {
        let text = if mode == "command" { "/status" } else { "question" };
        let mut script = if mode == "claude" { session_setup() } else { setup() };
        if mode == "unsupported" {
            let mut response: Value = serde_json::from_str(&initialize_response()).unwrap();
            response["result"]["agentInfo"]["name"] = json!("codex-acp");
            response["result"]["_meta"]["steering"] = json!({"supported":true});
            script[1] = says(rpc(response));
        }
        script.extend([
            expects(prompt_request(3, "work")),
            says(turn_started("copy-turn")),
            says(permission_request(0, "work", "approve work")),
            expects(permission_selected(0, "allow-once")),
            says(prompt_response(3, "end_turn")),
            expects(prompt_request(4, text)),
            says(prompt_response(4, "end_turn")),
            expects(prompt_request(999, "never sent")),
        ]);
        let harness = Harness::start(&script, &[]).await;
        harness.establish_session().await;
        let enabled = Arc::new(AtomicBool::new(true));
        let gate = enabled.clone();
        let mut config = harness.config();
        config.tuning.steering_gate =
            boss_engine_coordinator_chat::turns::RuntimeGate::new(move || gate.load(Ordering::SeqCst));
        let service = ChatService::start(config).await.unwrap();
        wait_live(&service).await;
        send(&service, "work", "work").await;
        wait_fetch(&service, "approval", |f| pending_permission(f).is_some()).await;
        // Changing the live gate, without replacing the service, restores queuing.
        enabled.store(mode != "disabled", Ordering::SeqCst);
        service
            .handle(CoordinatorChatOperation::Send {
                text: text.into(),
                client_message_id: "question".into(),
                attachments: Vec::new(),
                active_thread_id: None,
                queue_only: mode == "queue",
            })
            .await
            .unwrap();
        assert_eq!(
            texts(&service.fetch(0).await.unwrap(), CoordinatorChatMessageRole::Operator),
            ["work"],
            "{mode}"
        );
        service.answer_permission("0", "allow-once").await.unwrap();
        let done = wait_fetch(&service, "two separate turns", |f| turns_ended(f) == 2).await;
        assert_eq!(
            texts(&done, CoordinatorChatMessageRole::Operator),
            ["work", text],
            "{mode}"
        );
        assert!(
            !harness
                .intent_log()
                .iter()
                .any(|i| matches!(i, IntentRecordKind::Steering { .. })),
            "{mode}"
        );
        service.shutdown().await;
    }
}

#[tokio::test]
async fn ordinary_input_does_not_answer_or_bypass_a_pending_approval() {
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "work")),
        says(turn_started("copy-turn")),
        says(permission_request(0, "work", "approve work")),
        expects(permission_selected(0, "allow-once")),
        expects(steer(4, "question")),
        says(receipt(4, true)),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "work", "work").await;
    wait_fetch(&service, "approval", |f| pending_permission(f).is_some()).await;
    send(&service, "question", "question").await;
    let waiting = service.fetch(0).await.unwrap();
    assert!(pending_permission(&waiting).is_some());
    assert_eq!(texts(&waiting, CoordinatorChatMessageRole::Operator), ["work"]);
    service.answer_permission("0", "allow-once").await.unwrap();
    let done = wait_fetch(&service, "one completed turn", |f| turns_ended(f) == 1).await;
    assert_eq!(texts(&done, CoordinatorChatMessageRole::Operator), ["work", "question"]);
    service.shutdown().await;
}

#[tokio::test]
async fn uncertain_steering_releases_queue_after_turn_end_and_stop_returns_only_unsent_drafts() {
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "work")),
        says(turn_started("copy-turn")),
        says(tool_call("work", "working")),
        expects(steer(4, "maybe delivered")),
        says(rpc(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "error": {"code": -32603, "message": "internal error"}
        }))),
        expects(cancel_notification()),
        says(prompt_response(3, "cancelled")),
        expects(prompt_request(5, "definitely unsent")),
        says(prompt_response(5, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "work", "work").await;
    wait_fetch(&service, "running work", |f| f.items.len() >= 2).await;
    send(&service, "maybe delivered", "first").await;
    wait_fetch(&service, "uncertain delivery notice", |f| {
        f.items.iter().any(|item| {
            matches!(
                &item.kind,
                CoordinatorChatItemKind::Notice(notice)
                    if notice.text.contains("could not confirm message delivery")
            )
        })
    })
    .await;
    // Queue a second message behind the uncertain steering attempt.
    send(&service, "definitely unsent", "second").await;
    // Press Stop while the original turn is still active.
    let stopped = tokio::time::timeout(STEP_TIMEOUT, service.cancel())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stopped
            .returned_to_composer
            .iter()
            .map(|draft| draft.text.as_str())
            .collect::<Vec<_>>(),
        vec!["definitely unsent"]
    );
    assert!(service.is_idle().await.unwrap());
    // Retrying A is idempotent and must never resend it.
    send(&service, "maybe delivered", "first").await;
    // Retrying B sends it as a normal turn and completes once.
    send(&service, "definitely unsent", "second").await;
    let done = wait_fetch(&service, "second message delivered once", |f| turns_ended(f) == 2).await;
    assert_eq!(
        texts(&done, CoordinatorChatMessageRole::Operator),
        ["work", "definitely unsent"]
    );
    // Reconnect and verify replay keeps B once and never resends A.
    service.shutdown().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "maybe delivered", "first").await;
    let replayed = service.fetch(0).await.unwrap();
    assert_eq!(
        texts(&replayed, CoordinatorChatMessageRole::Operator),
        ["work", "definitely unsent"]
    );
    assert!(replayed.items.iter().any(|item| {
        matches!(
            &item.kind,
            CoordinatorChatItemKind::Notice(notice)
                if notice.text.contains("could not confirm message delivery")
        )
    }));
    service.shutdown().await;
}

#[tokio::test]
async fn activity_and_replacement_account_for_pending_steering() {
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "work")),
        says(turn_started("copy-turn")),
        says(tool_call("work", "waiting")),
        expects(steer(4, "in flight steer")),
        // Turn completes while steering acknowledgement is still pending.
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "work", "work").await;
    wait_fetch(&service, "work", |f| f.items.len() >= 2).await;
    send(&service, "in flight steer", "steer-1").await;
    // Queue a second unsent operator message behind the pending steer.
    send(&service, "queued draft", "queued-1").await;
    wait_fetch(&service, "turn ended while steer pending", |f| turns_ended(f) == 1).await;

    let snap = service.activity_snapshot().await.unwrap();
    assert!(snap.has_active_turn);
    assert!(!snap.is_quiescent());

    let prep = service.prepare_for_replacement().await.unwrap();
    assert!(prep.interrupted_turn);

    let returned = service.withdraw_for_replacement().await.unwrap();
    assert_eq!(
        returned.iter().map(|draft| draft.text.as_str()).collect::<Vec<_>>(),
        vec!["queued draft"]
    );
    service.shutdown().await;
}

#[tokio::test]
async fn withdrawal_cannot_cancel_steering_while_injection_is_unacknowledged() {
    let release = rpc(json!({"jsonrpc":"2.0", "id":100, "method":"test/release", "params":{}}));
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "work")),
        says(turn_started("copy-turn")),
        says(tool_call("work", "waiting")),
        expects(steer(4, "question")),
        expects(release.clone()),
        says(receipt(4, true)),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    send(&service, "work", "work").await;
    wait_fetch(&service, "running work", |f| f.items.len() >= 2).await;
    send(&service, "question", "question").await;
    // Observe the actual host write, with its receipt held by the scripted peer.
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            let records = boss_agent_host::journal::read_records(std::io::BufReader::new(
                std::fs::File::open(harness.generation.wire_path()).unwrap(),
            ))
            .unwrap();
            if records
                .iter()
                .any(|r| r.dir == Direction::ToAgent && r.line == steer(4, "question"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        service
            .withdraw_message(service.generation_id().to_owned(), "question".into())
            .await
            .unwrap(),
        boss_protocol::CoordinatorChatWithdrawalStatus::AlreadyDispatched
    );
    let pending = service.fetch(0).await.unwrap();
    let queue = pending.message_queue.unwrap();
    assert!(!queue.queued_client_message_ids.iter().any(|id| id == "question"));
    assert!(queue.withdrawn_client_message_ids.is_empty());
    assert_eq!(
        texts(&service.fetch(0).await.unwrap(), CoordinatorChatMessageRole::Operator),
        ["work"]
    );
    let mut raw = RawClient::connect(&harness.socket, 1).await;
    raw.send(&release).await;
    drop(raw);
    let complete = wait_fetch(&service, "injected question", |f| turns_ended(f) == 1).await;
    assert_eq!(
        texts(&complete, CoordinatorChatMessageRole::Operator),
        ["work", "question"]
    );
    service.shutdown().await;
    // Full intent replay must preserve delivery without an OperatorCancelled tombstone.
    std::fs::remove_file(harness.generation.snapshot_path()).unwrap();
    let service = harness.start_service().await;
    wait_live(&service).await;
    let replayed = service.fetch(0).await.unwrap();
    assert_eq!(replayed.items, complete.items);
    assert!(replayed.message_queue.unwrap().withdrawn_client_message_ids.is_empty());
    assert_eq!(
        service
            .withdraw_message(service.generation_id().to_owned(), "question".into())
            .await
            .unwrap(),
        boss_protocol::CoordinatorChatWithdrawalStatus::AlreadyDispatched
    );
    service.shutdown().await;
}

#[tokio::test]
async fn rejected_steering_can_be_resent_after_recreate_and_is_delivered_once() {
    let mut script = setup();
    script.extend([
        expects(prompt_request(3, "work")),
        says(turn_started("copy-turn")),
        says(tool_call("work", "still working")),
        expects(steer(4, "question")),
        says(receipt(4, false)),
        expects(prompt_request(999, "never sent")),
    ]);
    let mut harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let mut config = harness.config();
    config.tuning.strict_send_idempotency = boss_engine_coordinator_chat::turns::RuntimeGate::new(|| true);
    let service = ChatService::start(config).await.unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("work".into(), "work".into())
        .await
        .unwrap();
    wait_fetch(&service, "work", |f| f.items.len() >= 2).await;
    let first = service
        .send_operator_accepted("question".into(), "question".into(), vec![], String::new())
        .await
        .unwrap();
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            if harness
                .intent_log()
                .iter()
                .any(|record| matches!(record, IntentRecordKind::Requeued { .. }))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("rejected steering records Requeued in the intent log");
    service.shutdown().await;
    let _ = harness.host.kill().await;

    let mut next_script = setup();
    next_script.extend([
        expects(prompt_request(3, "question")),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(999, "never sent")),
    ]);
    let (next_generation, mut next_host, next_socket) = Harness::start_generation_in(
        harness.dir.path(),
        "h2.sock",
        "script2.jsonl",
        &next_script,
        &[],
        "BOSS_AGENT_HOST_TEST_CHILD",
    )
    .await;
    let mut raw = RawClient::connect(&next_socket, 1).await;
    raw.send(&initialize_request()).await;
    raw.wait_for_response(1).await;
    raw.send(&session_new_request()).await;
    raw.wait_for_response(2).await;
    drop(raw);

    let mut next_config = ServiceConfig {
        generation: next_generation,
        endpoint: HostEndpoint {
            socket_path: next_socket,
            peer_pid: i32::try_from(next_host.id().expect("next host running")).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: tuning(),
    };
    next_config.tuning.strict_send_idempotency = boss_engine_coordinator_chat::turns::RuntimeGate::new(|| true);
    let next_service = ChatService::start(next_config).await.unwrap();
    wait_live(&next_service).await;

    let resent = next_service
        .send_operator_accepted("question".into(), "question".into(), vec![], String::new())
        .await
        .unwrap();
    assert_ne!(resent.generation_id, first.generation_id);
    assert_ne!(resent.message_id, first.message_id);
    let done = wait_fetch(&next_service, "resent question delivered once", |f| turns_ended(f) == 1).await;
    assert_eq!(texts(&done, CoordinatorChatMessageRole::Operator), ["question"]);

    let retry = next_service
        .send_operator_accepted("question".into(), "question".into(), vec![], String::new())
        .await
        .unwrap();
    assert_eq!(retry.message_id, resent.message_id);
    assert_eq!(turns_ended(&next_service.fetch(0).await.unwrap()), 1);

    next_service.shutdown().await;
    let _ = next_host.kill().await;
}
