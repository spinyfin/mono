//! Automatic attribution through the real chat service and frontend socket.
use super::*;
use boss_engine_coordinator_chat::{ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig};
use boss_protocol::{CreateProductInput, WorkItemPatch};
use boss_work_db::WorkDbTestCreators;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

fn seed_thread(state: &ServerState) -> boss_protocol::CoordinatorThreadSummary {
    let product = state
        .work_db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Thread product")
                .build(),
        )
        .unwrap();
    state
        .work_db
        .save_coordinator_thread(
            &boss_protocol::CoordinatorThreadSummary::builder()
                .id("thr_test")
                .primary_product_id(product.id)
                .title("Cache rollout")
                .creation_trigger(boss_protocol::CoordinatorThreadCreationTrigger::Manual)
                .created_at(1)
                .updated_at(1)
                .last_activity_at(1)
                .build(),
        )
        .unwrap()
}

async fn thread_socket_request(
    reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    id: &str,
    payload: serde_json::Value,
) -> (serde_json::Value, Vec<serde_json::Value>) {
    let request = serde_json::json!({"request_id": id, "payload": payload});
    writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut pushes = Vec::new();
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            if frame["request_id"] == id {
                return (frame["payload"].clone(), pushes);
            }
            pushes.push(frame["payload"].clone());
        }
    })
    .await
    .unwrap_or_else(|error| panic!("thread RPC {id} response: {error}"))
}

mod native_completion;

#[tokio::test]
async fn detached_notice_flushes_when_an_empty_chat_is_attached() {
    let (state, _dir) = test_server_state();
    let thread = seed_thread(&state);
    state
        .work_db
        .queue_coordinator_thread_notice(
            "completion",
            "done",
            "Work finished.",
            None,
            std::slice::from_ref(&thread.id),
            200,
        )
        .unwrap();
    let (_host_dir, host, service) = start_thread_service(&state, false).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let page = state
                .work_db
                .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 10)
                .unwrap();
            if page.items.iter().any(|item| {
                matches!(&item.item.kind,
                boss_protocol::CoordinatorChatItemKind::Notice(notice) if notice.text == "Work finished.")
            }) {
                assert!(!page.item_threads.is_empty());
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pending notice archived without a user turn");
    assert!(host.sent_prompts().is_empty());
    assert!(service.fetch(0).await.unwrap().state.session_id.is_none());
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn root_project_rpc_and_work_notices_reach_live_pushes_and_filtered_history() {
    let (state, _dir) = test_server_state();
    let product = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Thread socket")
                .repo_remote_url("https://github.com/example/repository")
                .build(),
        )
        .unwrap();
    state.set_boss_pid(std::process::id() as i32);
    let (_host_dir, host, _service) = start_thread_service(&state, true).await;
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
            json!({"type":"coordinator_chat","op":"send","text":"Start a cache project","client_message_id":"kickoff"}),
        ),
    ] {
        let (response, _) = thread_socket_request(&mut reader, &mut writer, id, request).await;
        assert_ne!(response["type"], "error", "{id}: {response}");
    }
    let prompts = host.wait_for_prompt_count(1).await;
    let update =
        |value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root-session","update":value}});
    host.emit_from_agent(update(json!({"sessionUpdate":"tool_call","toolCallId":"create-project","title":"Create project","kind":"execute","status":"in_progress","rawInput":{"command":"boss project create"}})));
    let (coordinator_engine, coordinator_client) = tokio::net::UnixStream::pair().unwrap();
    let coordinator_connection = tokio::spawn(handle_frontend_connection(
        coordinator_engine,
        state.clone(),
        Some(std::process::id() as i32),
    ));
    let (coordinator_reader, mut coordinator_writer) = coordinator_client.into_split();
    let mut coordinator_reader = tokio::io::BufReader::new(coordinator_reader).lines();
    let (created, _) = thread_socket_request(
        &mut coordinator_reader,
        &mut coordinator_writer,
        "create",
        serde_json::to_value(FrontendRequest::CreateProject {
            input: boss_protocol::CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Cache rollout")
                .autostart(false)
                .build(),
        })
        .unwrap(),
    )
    .await;
    assert_eq!(created["type"], "work_item_created", "{created}");
    let project_id = created["item"]["id"].as_str().unwrap().to_owned();
    host.emit_from_agent(update(
        json!({"sessionUpdate":"tool_call_update","toolCallId":"create-project","status":"completed",
        "content":[{"type":"content","content":{"type":"text","text":project_id}}]}),
    ));
    host.finish_prompt(prompts[0].0);
    let tagged = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            let update = &frame["payload"]["event"]["update"];
            if update["type"] == "threads" && update["item_threads"].as_array().is_some_and(|tags| !tags.is_empty()) {
                return update.clone();
            }
        }
    })
    .await
    .expect("automatic root attribution push");
    let thread_id = tagged["upserted"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(tagged["upserted"][0]["primary_project_id"], project_id);
    let (history, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "history",
        json!({
            "type":"coordinator_chat","op":"fetch_history","thread_id":thread_id,"limit":100
        }),
    )
    .await;
    assert!(!history["outcome"]["items"].as_array().unwrap().is_empty(), "{history}");

    use boss_execution_contracts::ExecutionPublisher;
    let publisher = BrokerExecutionPublisher::builder()
        .work_db(state.work_db.clone())
        .event_bus(state.event_bus.clone())
        .topic_broker(state.topic_broker.clone())
        .work_revision(state.work_revision.clone())
        .metrics(state.metrics.clone())
        .build();
    publisher.set_thread_state(Arc::downgrade(&state));
    let child = state
        .work_db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project_id)
                .name("Rollout decision")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let question = serde_json::to_string(&boss_protocol::OperatorQuestion {
        text: "Use a gradual rollout?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Choose the rollout.".into(),
    })
    .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id,work_item_id,question_json,status,created_at)
         VALUES ('thread-question',?1,?2,'open','2026-12-16')",
            [child.id.as_str(), question.as_str()],
        )
        .unwrap();
    publisher
        .publish_work_item_changed(&product.id, &child.id, "question_opened")
        .await;
    let mut seen_notices = std::collections::BTreeSet::new();
    wait_for_notice_tag(&mut reader, &mut seen_notices).await;
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status='answered' WHERE id='thread-question'",
            [],
        )
        .unwrap();

    state
        .work_db
        .update_work_item(&project_id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    crate::app::handler_helpers::publish_work_invalidation(
        &state,
        "test",
        "completion",
        vec![],
        "project_completed",
        Some(product.id.clone()),
        vec![project_id.clone()],
    )
    .await;
    // A duplicate broker notification uses the same outbox transition.
    publisher
        .publish_work_item_changed(&product.id, &project_id, "completion")
        .await;
    wait_for_notice_tag(&mut reader, &mut seen_notices).await;
    let (history, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "completed-history",
        json!({
            "type":"coordinator_chat","op":"fetch_history","thread_id":thread_id,"limit":100
        }),
    )
    .await;
    let page: boss_protocol::CoordinatorChatOutcome = serde_json::from_value(history["outcome"].clone()).unwrap();
    let boss_protocol::CoordinatorChatOutcome::History(page) = page else {
        panic!("expected history");
    };
    let notices = page
        .items
        .iter()
        .filter(|i| matches!(i.item.kind, boss_protocol::CoordinatorChatItemKind::Notice(_)))
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 2);
    for notice in notices {
        assert!(
            page.item_threads
                .iter()
                .any(|tag| tag.item_uid == notice.item_uid && tag.thread_ids.contains(&thread_id))
        );
    }
    assert_eq!(host.sent_prompts().len(), 1, "notices must not prompt the model");
    state.shutdown_coordinator_chat().await;
    coordinator_connection.abort();
    let _ = coordinator_connection.await;
    connection.abort();
    let _ = connection.await;
}

async fn wait_for_notice_tag(
    reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    seen: &mut std::collections::BTreeSet<String>,
) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            if frame["payload"]["event"]["update"]["item_threads"]
                .as_array()
                .is_some_and(|tags| {
                    tags.iter().any(|tag| {
                        tag["item_uid"]
                            .as_str()
                            .is_some_and(|id| id.contains("intent-notice-key-") && seen.insert(id.to_owned()))
                    })
                })
            {
                break;
            }
        }
    })
    .await
    .expect("work notice tag push");
}

async fn start_thread_service(
    state: &Arc<ServerState>,
    established: bool,
) -> (
    tempfile::TempDir,
    boss_engine_coordinator_chat_mock_host::MockHost,
    ChatService,
) {
    start_thread_service_with_driver(state, established, false).await
}

async fn start_thread_service_with_driver(
    state: &Arc<ServerState>,
    established: bool,
    codex: bool,
) -> (
    tempfile::TempDir,
    boss_engine_coordinator_chat_mock_host::MockHost,
    ChatService,
) {
    let host_dir = tempfile::Builder::new().prefix("threads").tempdir().unwrap();
    let generation = GenerationStore::new(host_dir.path().join("chat")).create().unwrap();
    let mut initial = if established {
        boss_engine_coordinator_chat_mock_host::session_established_records("root-session")
    } else {
        Vec::new()
    };
    if codex {
        for record in &mut initial {
            let mut value: serde_json::Value = serde_json::from_str(&record.line).unwrap();
            if value.pointer("/result/agentInfo").is_some() {
                value["result"]["agentInfo"]["name"] = json!("codex-acp");
                record.line = value.to_string();
            }
        }
    }
    std::fs::write(
        generation.wire_path(),
        initial
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect::<String>(),
    )
    .unwrap();
    std::fs::write(generation.dir().join("setup-complete"), b"").unwrap();
    let host = boss_engine_coordinator_chat_mock_host::MockHost::start(
        host_dir.path(),
        generation.wire_path(),
        initial,
        false,
    );
    let service = ChatService::start(ServiceConfig {
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        generation,
        redactor: CredentialRedactor::none(),
        tuning: Default::default(),
    })
    .await
    .unwrap();
    {
        let guard = state.coordinator.tmux_lock.lock().await;
        state.install_coordinator_chat_service(service.clone(), &guard).await;
    }
    (host_dir, host, service)
}
