use super::*;

#[tokio::test]
async fn native_completion_reaches_live_threads_and_reconnect_with_runtime_switch() {
    let (state, _dir) = test_server_state();
    let flag = boss_feature_flags::COORDINATOR_THREAD_COMPLETION_FLAG;
    assert!(state.feature_flags.is_enabled(flag));
    state.feature_flags.set(flag, false).unwrap();
    let product = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Native research")
                .repo_remote_url("https://github.com/example/repository")
                .build(),
        )
        .unwrap();
    let (_host_dir, host, service) = start_thread_service_with_driver(&state, true, true).await;
    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    for (id, request) in [
        ("register", json!({"type":"register_app_session"})),
        (
            "subscribe",
            json!({"type":"subscribe","topics":[boss_protocol::TOPIC_COORDINATOR_CHAT]}),
        ),
        (
            "select",
            json!({"type":"report_selected_product","product_id":product.id}),
        ),
        (
            "send",
            json!({"type":"coordinator_chat","op":"send","text":"Research the design","client_message_id":"native"}),
        ),
    ] {
        let (response, _) = thread_socket_request(&mut reader, &mut writer, id, request).await;
        assert_ne!(response["type"], "error", "{response}");
    }
    let prompts = host.wait_for_prompt_count(1).await;
    let update = |value| {
        json!({"jsonrpc":"2.0","method":"session/update",
        "params":{"sessionId":"root-session","update":value}})
    };
    host.emit_from_agent(update(
        json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"design:generation:2",
        "name":"Design gate","launchMode":"background"}),
    ));
    host.finish_prompt(prompts[0].0);
    let active = wait_for_thread_status(&mut reader, "active").await;
    let thread_id = active["id"].as_str().unwrap().to_owned();
    let completed = update(json!({"sessionUpdate":"subagent_state_update",
        "subagentSessionId":"design:generation:2","state":"completed"}));
    host.emit_from_agent(completed.clone());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let stored = state.work_db.get_coordinator_thread(&thread_id).unwrap().unwrap();
            if stored.status_line.is_empty() {
                assert_eq!(stored.status, boss_protocol::CoordinatorThreadStatus::Active);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disabled switch preserves parent-turn-only behavior");
    state.feature_flags.set(flag, true).unwrap();
    // A duplicate terminal update is sufficient to retry durable reconciliation;
    // the parent need not finish its engine-triggered wake prompt.
    host.emit_from_agent(completed);
    let reported = wait_for_thread_status(&mut reader, "reported").await;
    assert_eq!(reported["id"], thread_id);
    assert_eq!(reported["status_line"], "Result reported in chat");
    assert!(!reported["reported_at"].is_null());
    assert!(reported["last_seen_at"].is_null());
    let (seen, _) = thread_socket_request(&mut reader, &mut writer, "seen",
        json!({"type":"coordinator_chat","op":"mark_thread_seen","thread_id":thread_id,"seen_ts_ms":reported["reported_at"]})).await;
    assert_ne!(seen["type"], "error", "{seen}");
    drop(writer);
    connection.abort();
    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    thread_socket_request(
        &mut reader,
        &mut writer,
        "register-again",
        json!({"type":"register_app_session"}),
    )
    .await;
    let (fetched, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "threads",
        json!({"type":"coordinator_chat","op":"list_threads","product_id":product.id}),
    )
    .await;
    let row = fetched["outcome"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == thread_id)
        .unwrap();
    assert_eq!(row["status"], "reported");
    assert_eq!(row["reported_at"], reported["reported_at"]);
    assert_eq!(row["last_seen_at"], reported["reported_at"]);
    assert!(service.fetch(0).await.unwrap().items.iter().any(|item|
        matches!(&item.kind, boss_protocol::CoordinatorChatItemKind::Agent(agent)
            if agent.session_id == "design:generation:2" && agent.status == boss_protocol::CoordinatorChatAgentStatus::Completed)));
    drop(writer);
    connection.abort();
    state.shutdown_coordinator_chat().await;
}

async fn wait_for_thread_status(
    reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    status: &str,
) -> serde_json::Value {
    let mut frames = Vec::new();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            frames.push(frame.clone());
            let update = &frame["payload"]["event"]["update"];
            if update["type"] == "threads"
                && let Some(row) = update["upserted"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|r| r["status"] == status))
            {
                return row.clone();
            }
        }
    })
    .await;
    result.unwrap_or_else(|err| panic!("expected {status} thread update: {err}; frames: {frames:?}"))
}
