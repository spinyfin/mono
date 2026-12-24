use super::*;
use boss_engine_coordinator_chat::turns::RuntimeGate;
use boss_protocol::CoordinatorChatWithdrawalStatus as Withdrawal;

async fn withdraw(service: &ChatService, id: &str) -> Result<Withdrawal, ChatError> {
    let result = service
        .handle(CoordinatorChatOperation::WithdrawMessage {
            generation: service.generation_id().to_owned(),
            client_message_id: id.to_owned(),
        })
        .await?;
    match result {
        CoordinatorChatOutcome::MessageWithdrawal {
            generation,
            client_message_id,
            status,
        } => {
            assert_eq!(generation, service.generation_id());
            assert_eq!(client_message_id, id);
            Ok(status)
        }
        other => panic!("unexpected withdrawal response: {other:?}"),
    }
}

async fn cancel_middle_and_replay(with_snapshot: bool) {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "busy")),
        says(permission_request(0, "tool", "keep the current turn running")),
        expects(permission_selected(0, "allow-once")),
        says(prompt_response(3, "end_turn")),
        expects(image_prompt_request(4, "identical")),
        says(prompt_response(4, "end_turn")),
        expects(prompt_request(5, "last")),
        says(prompt_response(5, "end_turn")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let enabled = Arc::new(AtomicBool::new(true));
    let gate = enabled.clone();
    let service = ChatService::start(harness.config_with(
        harness.host_pid(),
        ServiceTuning {
            withdrawal_gate: RuntimeGate::new(move || gate.load(Ordering::SeqCst)),
            ..tuning()
        },
    ))
    .await
    .unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("busy".into(), "busy-id".into())
        .await
        .unwrap();
    wait_fetch(&service, "busy permission", |f| pending_permission(f).is_some()).await;
    service
        .send_operator_message_with_attachments("identical".into(), "first-id".into(), vec![image_attachment(&harness)])
        .await
        .unwrap();
    service
        .send_operator_message("identical".into(), "middle-id".into())
        .await
        .unwrap();
    service
        .send_operator_message("last".into(), "last-id".into())
        .await
        .unwrap();

    enabled.store(false, Ordering::SeqCst);
    assert!(matches!(
        withdraw(&service, "middle-id").await,
        Err(ChatError::Rejected(_))
    ));
    enabled.store(true, Ordering::SeqCst);
    assert!(matches!(
        service
            .withdraw_message("other-generation".into(), "middle-id".into())
            .await,
        Err(ChatError::Rejected(_))
    ));
    assert_eq!(
        withdraw(&service, "busy-id").await.unwrap(),
        Withdrawal::AlreadyDispatched
    );
    assert_eq!(withdraw(&service, "unknown-id").await.unwrap(), Withdrawal::NotFound);
    let (first_click, second_click) = tokio::join!(withdraw(&service, "middle-id"), withdraw(&service, "middle-id"));
    assert_eq!(first_click.unwrap(), Withdrawal::Withdrawn);
    assert_eq!(second_click.unwrap(), Withdrawal::Withdrawn);
    enabled.store(false, Ordering::SeqCst);
    assert_eq!(withdraw(&service, "middle-id").await.unwrap(), Withdrawal::Withdrawn);
    let snapshot = service.fetch(0).await.unwrap();
    assert!(pending_permission(&snapshot).is_some());
    assert!(!snapshot.state.cancel_requested);
    service.shutdown().await;
    if !with_snapshot {
        std::fs::remove_file(harness.generation.snapshot_path()).unwrap();
    }

    let recovered = harness.start_service().await;
    wait_live(&recovered).await;
    // Simulates losing the withdrawal reply and replaying both requests after reconnect.
    assert_eq!(withdraw(&recovered, "middle-id").await.unwrap(), Withdrawal::Withdrawn);
    recovered
        .send_operator_message("identical".into(), "middle-id".into())
        .await
        .unwrap();
    recovered.answer_permission("0", "allow-once").await.unwrap();
    let done = wait_fetch(&recovered, "only the remaining messages", |f| turns_ended(f) == 3).await;
    let delivered = messages(&done, CoordinatorChatMessageRole::Operator);
    assert_eq!(
        delivered
            .iter()
            .map(|m| m.client_message_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("busy-id"), Some("first-id"), Some("last-id")]
    );
    assert_eq!(delivered[1].images.len(), 1);
    assert_eq!(
        withdraw(&recovered, "last-id").await.unwrap(),
        Withdrawal::AlreadyDispatched
    );
    assert_eq!(done.state.phase, CoordinatorChatConnectionPhase::Idle);
    recovered.shutdown().await;
}

#[tokio::test]
async fn middle_cancellation_survives_snapshot_and_retries() {
    cancel_middle_and_replay(true).await;
}

#[tokio::test]
async fn middle_cancellation_survives_full_replay_and_retries() {
    cancel_middle_and_replay(false).await;
}

#[tokio::test]
async fn withdrawal_racing_turn_completion_never_interrupts_delivery() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "busy")),
        says(permission_request(0, "tool", "wait")),
        expects(permission_selected(0, "allow-once")),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(4, "racing")),
        says(prompt_response(4, "end_turn")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    service
        .send_operator_message("busy".into(), "busy-id".into())
        .await
        .unwrap();
    wait_fetch(&service, "permission", |f| pending_permission(f).is_some()).await;
    service
        .send_operator_message("racing".into(), "racing-id".into())
        .await
        .unwrap();
    let (release, withdrawal) = tokio::join!(
        service.answer_permission("0", "allow-once"),
        withdraw(&service, "racing-id")
    );
    release.unwrap();
    let outcome = withdrawal.unwrap();
    let expected_turns = match outcome {
        Withdrawal::Withdrawn => 1,
        Withdrawal::AlreadyDispatched => 2,
        Withdrawal::NotFound => panic!("the accepted id cannot disappear"),
    };
    let done = wait_fetch(&service, "racing turn completion", |f| turns_ended(f) == expected_turns).await;
    let delivered = messages(&done, CoordinatorChatMessageRole::Operator);
    assert_eq!(
        delivered
            .iter()
            .any(|m| m.client_message_id.as_deref() == Some("racing-id")),
        outcome == Withdrawal::AlreadyDispatched
    );
    assert!(!done.state.cancel_requested);
    assert!(
        done.message_queue
            .as_ref()
            .unwrap()
            .queued_client_message_ids
            .is_empty()
    );
    service.shutdown().await;
}

#[tokio::test]
async fn cancelled_prompt_is_not_redelivered_on_retry_after_recreate() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "busy")),
        says(permission_request(0, "tool", "wait")),
        expects(prompt_request(999, "never sent")),
    ]);
    let mut harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let mut config = harness.config();
    config.tuning.strict_send_idempotency = boss_engine_coordinator_chat::turns::RuntimeGate::new(|| true);
    let service = ChatService::start(config).await.unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("busy".into(), "busy-id".into())
        .await
        .unwrap();
    wait_fetch(&service, "permission", |f| pending_permission(f).is_some()).await;
    let cancelled = service
        .send_operator_accepted("cancel me".into(), "cancel-id".into(), vec![], String::new())
        .await
        .unwrap();
    assert_eq!(withdraw(&service, "cancel-id").await.unwrap(), Withdrawal::Withdrawn);
    service.shutdown().await;
    let _ = harness.host.kill().await;

    let mut next_script = session_setup();
    next_script.push(expects(prompt_request(999, "never sent")));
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

    let retry = next_service
        .send_operator_accepted("cancel me".into(), "cancel-id".into(), vec![], String::new())
        .await
        .unwrap();
    assert_eq!(retry.generation_id, cancelled.generation_id);
    assert_eq!(retry.message_id, cancelled.message_id);
    let fetched = next_service.fetch(0).await.unwrap();
    assert!(messages(&fetched, CoordinatorChatMessageRole::Operator).is_empty());

    next_service.shutdown().await;
    let _ = next_host.kill().await;
}

#[tokio::test]
async fn a_retry_with_a_rejected_attachment_does_not_return_the_receipt() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "busy")),
        says(permission_request(0, "tool", "wait")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let mut config = harness.config();
    config.tuning.strict_send_idempotency = RuntimeGate::new(|| true);
    let service = ChatService::start(config).await.unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("busy".into(), "busy-id".into())
        .await
        .unwrap();
    wait_fetch(&service, "permission", |f| pending_permission(f).is_some()).await;
    let send = |sources| service.send_operator_accepted("draft".into(), "draft-id".into(), sources, String::new());
    send(vec![]).await.unwrap();

    let unsupported = boss_engine_coordinator_chat::ImageSource::Bytes {
        data: b"not an image".to_vec(),
        mime_type: "image/png".into(),
        filename: None,
    };
    assert!(matches!(
        send(vec![unsupported]).await,
        Err(ChatError::AttachmentsRejected(_))
    ));
    service.shutdown().await;
}

#[tokio::test]
async fn stopping_a_recovered_prompt_releases_its_rebuilt_receipt() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "busy")),
        says(permission_request(0, "tool", "wait")),
        expects(permission_cancelled(0)),
        expects(cancel_notification()),
        says(prompt_response(3, "cancelled")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let mut config = harness.config();
    config.tuning.strict_send_idempotency = RuntimeGate::new(|| true);
    let service = ChatService::start(config).await.unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("busy".into(), "busy-id".into())
        .await
        .unwrap();
    wait_fetch(&service, "permission", |f| pending_permission(f).is_some()).await;
    service
        .send_operator_accepted("first draft".into(), "draft-id".into(), vec![], String::new())
        .await
        .unwrap();
    service.shutdown().await;
    // Lose the persisted receipts: the next start rebuilds them from the queue.
    let receipts = harness.generation.dir().parent().unwrap().join("accepted-sends.jsonl");
    std::fs::remove_file(&receipts).unwrap();

    let mut config = harness.config();
    config.tuning.strict_send_idempotency = RuntimeGate::new(|| true);
    let service = ChatService::start(config).await.unwrap();
    wait_live(&service).await;
    // Stop returns the draft to the composer, which may send it again.
    let outcome = service.cancel().await.unwrap();
    assert_eq!(outcome.returned_to_composer.len(), 1);
    service
        .send_operator_accepted("second draft".into(), "draft-id".into(), vec![], String::new())
        .await
        .unwrap();

    let queued_texts: Vec<_> = harness
        .intent_log()
        .into_iter()
        .filter_map(|record| match record {
            IntentRecordKind::Queued { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        queued_texts.iter().any(|text| text == "second draft"),
        "a withdrawn prompt's id must be usable again, got {queued_texts:?}"
    );
    service.shutdown().await;
}
