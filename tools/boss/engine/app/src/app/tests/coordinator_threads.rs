//! Automatic attribution through the real chat service and frontend socket.
use super::*;
use boss_engine_coordinator_chat::{ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig};
use boss_engine_test_support::frontend::{seed_thread, thread_socket_request};
use boss_protocol::{CreateProductInput, WorkItemPatch};
use boss_work_db::WorkDbTestCreators;
use serde_json::json;
use tokio::io::AsyncBufReadExt;

mod native_completion;

#[tokio::test]
async fn detached_notice_flushes_when_an_empty_chat_is_attached() {
    let (state, _dir) = test_server_state();
    let thread = seed_thread(&state.work_db);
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
    let thread = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut saw_tags = false;
        let mut upserted_thread = None;
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            let update = &frame["payload"]["event"]["update"];
            if update["type"] == "threads" {
                saw_tags |= update["item_threads"].as_array().is_some_and(|tags| !tags.is_empty());
                if let Some(row) = update["upserted"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row["primary_project_id"] == project_id))
                {
                    upserted_thread = Some(row.clone());
                }
                if saw_tags && upserted_thread.is_some() {
                    return upserted_thread.unwrap();
                }
            }
        }
    })
    .await
    .expect("automatic root attribution push");
    let thread_id = thread["id"].as_str().unwrap().to_owned();
    assert_eq!(thread["primary_project_id"], project_id);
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

async fn send_threads_rpc(
    state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    operation: boss_protocol::CoordinatorThreadsOperation,
) -> serde_json::Value {
    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), peer_pid));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    let (response, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "threads-rpc",
        serde_json::to_value(FrontendRequest::CoordinatorThreads { operation }).unwrap(),
    )
    .await;
    drop(writer);
    drop(reader);
    let _ = connection.await;
    response
}

#[tokio::test]
async fn coordinator_threads_rpc_enforces_tier_confinement_and_full_lifecycle() {
    use boss_protocol::{
        CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
        CoordinatorThreadsOperation as Op, CoordinatorThreadsOutcome,
    };
    use boss_work_db::{
        COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, CoordinatorHistoryItemInput, CoordinatorHistorySessionInput,
        CoordinatorHistoryTurnInput, PRODUCT_SOURCE_EXPLICIT,
    };

    let (state, _dir) = test_server_state();
    let product_a = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Alpha")
                .repo_remote_url("https://github.com/example/alpha")
                .build(),
        )
        .unwrap();
    let product_b = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Beta")
                .repo_remote_url("https://github.com/example/beta")
                .build(),
        )
        .unwrap();
    let chore_b = boss_engine_runtime::test_support::create_test_chore_manual(
        &state.work_db,
        product_b.id.clone(),
        "Ship dual CAS",
    );

    // Seed two durable history sessions (one containing a secret to verify
    // fail-closed redaction on `show`).
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "tok-secret-test", "opus", None)
        .unwrap();
    let secret = state
        .work_db
        .ensure_coordinator_handoff_authorization("tok-secret-test")
        .unwrap();
    for (gen_id, driver, ts, text) in [
        (
            "gen-one",
            "claude",
            1_700_000_000_000i64,
            format!("First session message with secret {secret}"),
        ),
        (
            "gen-two",
            "codex",
            1_700_000_100_000i64,
            "Second session follow-up after driver switch".to_owned(),
        ),
    ] {
        let session_id = format!("gen:{gen_id}");
        let turn_uid = format!("{session_id}:turn:1");
        let item = CoordinatorChatItem {
            id: "msg-1".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: ts as u64,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text(text.clone())
                    .build(),
            ),
        };
        state
            .work_db
            .persist_coordinator_history_session(
                &CoordinatorHistorySessionInput::builder()
                    .session_id(&session_id)
                    .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
                    .generation_id(gen_id)
                    .driver(driver)
                    .source_key(&session_id)
                    .started_at_ms(ts)
                    .build(),
                &[CoordinatorHistoryTurnInput::builder()
                    .turn_uid(&turn_uid)
                    .turn_seq(1)
                    .primary_product_id(&product_a.id)
                    .product_source(PRODUCT_SOURCE_EXPLICIT)
                    .product_ids(vec![product_a.id.clone()])
                    .started_at_ms(ts)
                    .ended_at_ms(ts + 10)
                    .items(vec![
                        CoordinatorHistoryItemInput::builder()
                            .item_uid(format!("{session_id}:msg-1"))
                            .item_id("msg-1")
                            .item_seq(1)
                            .created_at_ms(ts)
                            .item_kind("message")
                            .item_json(serde_json::to_string(&item).unwrap())
                            .searchable_text(text)
                            .build(),
                    ])
                    .build()],
            )
            .unwrap();
    }

    let self_pid = std::process::id() as libc::pid_t;

    // 1. Worker, Progression, and BackgroundCoordinator are all refused.
    state.worker_registry.register(self_pid, "exec_worker");
    let denied_worker = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::List {
            product_id: None,
            all_products: true,
            include_closed: false,
            search: None,
        },
    )
    .await;
    assert_eq!(denied_worker["type"], "worker_tier_denied", "{denied_worker}");
    state.worker_registry.forget_run_pids("exec_worker");

    state
        .worker_registry
        .register_for_run(self_pid, "exec_prog", true, Some(&state.work_db));
    let denied_prog = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::List {
            product_id: None,
            all_products: true,
            include_closed: false,
            search: None,
        },
    )
    .await;
    assert_eq!(denied_prog["type"], "worker_tier_denied", "{denied_prog}");
    state.worker_registry.forget_run_pids("exec_prog");

    state.set_bg_coordinator_pid(Some(self_pid));
    let denied_bg = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::List {
            product_id: None,
            all_products: true,
            include_closed: false,
            search: None,
        },
    )
    .await;
    assert_eq!(denied_bg["type"], "worker_tier_denied", "{denied_bg}");
    state.set_bg_coordinator_pid(None);

    // 2. Interactive coordinator (`PeerClass::Coordinator`) can create, tag, show,
    //    rename, close, reopen, and untag.
    state.set_boss_pid(self_pid);
    let created = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Tag {
            thread_id: None,
            new_title: Some("Dual CAS migration".into()),
            product_id: Some(product_a.slug.clone()),
            turn: Some("gen:gen-one:turn:1".into()),
            link: Some(chore_b.id.clone()),
        },
    )
    .await;
    assert_eq!(created["type"], "coordinator_threads_result", "{created}");
    let CoordinatorThreadsOutcome::Updated {
        thread,
        tagged_items,
        threads_enabled,
        ..
    } = serde_json::from_value(created["outcome"].clone()).unwrap()
    else {
        panic!("expected updated outcome: {created}");
    };
    assert!(threads_enabled);
    assert_eq!(tagged_items, 1);
    assert!(thread.product_ids.contains(&product_a.id));
    assert!(thread.product_ids.contains(&product_b.id));
    let thread_id = thread.id.clone();

    // With no live chat snapshot `--turn current` is refused; the explicit turn
    // uid tags the second session's turn.
    let tag_turn = |turn: &str| Op::Tag {
        thread_id: Some(thread_id.clone()),
        new_title: None,
        product_id: None,
        turn: Some(turn.to_owned()),
        link: None,
    };
    let refused = send_threads_rpc(&state, Some(self_pid), tag_turn("current")).await;
    assert_eq!(refused["type"], "work_error", "{refused}");
    let tagged = send_threads_rpc(&state, Some(self_pid), tag_turn("gen:gen-two:turn:1")).await;
    assert_eq!(tagged["type"], "coordinator_threads_result", "{tagged}");

    // Show returns redacted cross-session excerpts from both Claude and Codex sessions.
    let shown = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Show {
            selector: "Dual CAS".into(),
            limit: Some(10),
        },
    )
    .await;
    let CoordinatorThreadsOutcome::Show {
        thread: shown_thread,
        excerpts,
        total_items,
        truncated,
        fenced_text,
        ..
    } = serde_json::from_value(shown["outcome"].clone()).unwrap()
    else {
        panic!("expected show outcome: {shown}");
    };
    assert_eq!(shown_thread.id, thread_id);
    assert_eq!(total_items, 2);
    assert!(!truncated);
    assert_eq!(excerpts.len(), 2);
    assert_eq!(excerpts[0].driver, "claude");
    assert!(!fenced_text.contains(&secret), "secret leaked: {fenced_text:?}");
    assert_eq!(excerpts[1].driver, "codex");
    assert!(fenced_text.contains("Second session follow-up"), "{fenced_text}");

    // Rename, close, list (excluded unless include_closed), reopen, and untag.
    let renamed = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Rename {
            thread_id: thread_id.clone(),
            title: "CAS rollout".into(),
            status_line: Some("Waiting on PR".into()),
        },
    )
    .await;
    let CoordinatorThreadsOutcome::Updated { thread, .. } = serde_json::from_value(renamed["outcome"].clone()).unwrap()
    else {
        panic!("expected updated");
    };
    assert_eq!(thread.title, "CAS rollout");
    assert_eq!(thread.status_line, "Waiting on PR");

    let closed = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Close {
            thread_id: thread_id.clone(),
        },
    )
    .await;
    assert_eq!(closed["outcome"]["thread"]["status"], "closed");

    // Plain human terminal (`PeerClass::Other`) can list and reopen too.
    state.clear_boss_pid();
    let listed_open = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::List {
            product_id: Some(product_a.id.clone()),
            all_products: false,
            include_closed: false,
            search: None,
        },
    )
    .await;
    assert_eq!(listed_open["outcome"]["threads"].as_array().unwrap().len(), 0);

    let listed_all = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::List {
            product_id: None,
            all_products: true,
            include_closed: true,
            search: Some("CAS".into()),
        },
    )
    .await;
    assert_eq!(listed_all["outcome"]["threads"].as_array().unwrap().len(), 1);

    let reopened = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Reopen {
            thread_id: thread_id.clone(),
        },
    )
    .await;
    assert_eq!(reopened["outcome"]["thread"]["status"], "active");

    let untagged = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Untag {
            thread_id: thread_id.clone(),
            turn: Some("gen:gen-two:turn:1".into()),
            link: Some(chore_b.id.clone()),
        },
    )
    .await;
    let CoordinatorThreadsOutcome::Updated {
        thread, untagged_items, ..
    } = serde_json::from_value(untagged["outcome"].clone()).unwrap()
    else {
        panic!("expected updated");
    };
    assert_eq!(untagged_items, 1);
    assert!(thread.links.is_empty());

    // 3. Kill switch off: `list` returns empty with `threads_enabled: false`,
    //    mutations return `WorkError`, durable `show` still reads with `threads_enabled: false`.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREADS_FLAG, false)
        .unwrap();
    let disabled_list = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::List {
            product_id: None,
            all_products: true,
            include_closed: true,
            search: None,
        },
    )
    .await;
    assert_eq!(disabled_list["outcome"]["threads_enabled"], false);
    assert!(disabled_list["outcome"]["threads"].as_array().unwrap().is_empty());

    let disabled_close = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Close {
            thread_id: thread_id.clone(),
        },
    )
    .await;
    assert_eq!(disabled_close["type"], "work_error", "{disabled_close}");

    let durable_show = send_threads_rpc(
        &state,
        Some(self_pid),
        Op::Show {
            selector: thread_id,
            limit: None,
        },
    )
    .await;
    assert_eq!(durable_show["outcome"]["threads_enabled"], false);
    assert_eq!(durable_show["outcome"]["excerpts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn turn_current_uses_live_chat_and_skips_trailing_notice() {
    use boss_engine_coordinator_chat::TurnKind;
    use boss_protocol::{
        CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
        CoordinatorChatNoticeKind, CoordinatorThreadsOperation as Op, CoordinatorThreadsOutcome,
    };
    use boss_work_db::{
        COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, CoordinatorHistoryItemInput, CoordinatorHistorySessionInput,
        CoordinatorHistoryTurnInput, PRODUCT_SOURCE_EXPLICIT,
    };

    let (state, _dir) = test_server_state();
    let product = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Live current")
                .repo_remote_url("https://github.com/example/live")
                .build(),
        )
        .unwrap();
    let older_turn = "gen:archived:turn:1";
    let older_item = CoordinatorChatItem {
        id: "old-msg".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 9_000,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Operator)
                .text("older archived turn")
                .build(),
        ),
    };
    state
        .work_db
        .persist_coordinator_history_session(
            &CoordinatorHistorySessionInput::builder()
                .session_id("gen:archived")
                .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
                .generation_id("archived")
                .driver("claude")
                .source_key("gen:archived")
                .started_at_ms(9_000)
                .build(),
            &[CoordinatorHistoryTurnInput::builder()
                .turn_uid(older_turn)
                .turn_seq(1)
                .primary_product_id(&product.id)
                .product_source(PRODUCT_SOURCE_EXPLICIT)
                .product_ids(vec![product.id.clone()])
                .started_at_ms(9_000)
                .ended_at_ms(9_999_999_999_999i64)
                .items(vec![
                    CoordinatorHistoryItemInput::builder()
                        .item_uid("gen:archived:old-msg")
                        .item_id("old-msg")
                        .item_seq(1)
                        .created_at_ms(9_000)
                        .item_kind("message")
                        .item_json(serde_json::to_string(&older_item).unwrap())
                        .searchable_text("older archived turn")
                        .build(),
                ])
                .build()],
        )
        .unwrap();

    let created = send_threads_rpc(
        &state,
        Some(std::process::id() as libc::pid_t),
        Op::Tag {
            thread_id: None,
            new_title: Some("Live thread".into()),
            product_id: Some(product.slug.clone()),
            turn: Some(older_turn.into()),
            link: None,
        },
    )
    .await;
    assert_eq!(created["type"], "coordinator_threads_result", "{created}");
    let CoordinatorThreadsOutcome::Updated { thread, .. } = serde_json::from_value(created["outcome"].clone()).unwrap()
    else {
        panic!("expected updated: {created}");
    };
    let thread_id = thread.id.clone();
    assert_eq!(state.work_db.count_coordinator_thread_items(&thread_id).unwrap(), 1);

    let host_dir = tempfile::Builder::new().prefix("threads-live").tempdir().unwrap();
    let generation = GenerationStore::new(host_dir.path().join("chat")).create().unwrap();
    let initial = boss_engine_coordinator_chat_mock_host::session_established_records("live-session");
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
    state.set_live_coordinator_chat_service(Some(service.clone()));

    service
        .send_operator_message("current in-flight turn".to_owned(), "cm-live".to_owned())
        .await
        .unwrap();
    let prompts = host.wait_for_prompt_count(1).await;
    host.finish_prompt(prompts[0].0);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let snapshot = service.attribution_snapshot().await.unwrap();
            if snapshot
                .turns
                .iter()
                .any(|turn| turn.kind != TurnKind::Notice && turn.completed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("operator turn completed");
    service
        .append_notice_once(
            "trailing-notice".into(),
            CoordinatorChatNoticeKind::Info,
            "trailing notice after the live turn".into(),
        )
        .await
        .unwrap();
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let snapshot = service.attribution_snapshot().await.unwrap();
            if snapshot.turns.last().is_some_and(|turn| turn.kind == TurnKind::Notice)
                && snapshot.turns.iter().any(|turn| turn.kind != TurnKind::Notice)
            {
                return snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("live snapshot with trailing notice");

    state.set_boss_pid(std::process::id() as i32);
    let too_early = send_threads_rpc(
        &state,
        Some(std::process::id() as libc::pid_t),
        Op::Tag {
            thread_id: Some(thread_id.clone()),
            new_title: None,
            product_id: None,
            turn: Some("current".into()),
            link: None,
        },
    )
    .await;
    assert_eq!(too_early["type"], "work_error", "{too_early}");
    assert!(
        too_early["message"]
            .as_str()
            .unwrap_or_default()
            .contains("not archived yet"),
        "{too_early}"
    );
    assert_eq!(state.work_db.count_coordinator_thread_items(&thread_id).unwrap(), 1);

    let live = snapshot
        .turns
        .iter()
        .rev()
        .find(|turn| turn.kind != TurnKind::Notice)
        .unwrap();
    let generation_id = service.generation_id().to_owned();
    let session_id = format!("gen:{generation_id}");
    let live_turn_uid = format!("{session_id}:turn:2");
    let live_items: Vec<_> = live
        .item_ids
        .iter()
        .enumerate()
        .map(|(i, item_id)| {
            let item = CoordinatorChatItem {
                id: item_id.clone(),
                seq: i as u64 + 1,
                updated_seq: i as u64 + 1,
                ts_ms: 50,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Operator)
                        .text("current in-flight turn")
                        .build(),
                ),
            };
            CoordinatorHistoryItemInput::builder()
                .item_uid(format!("{session_id}:{item_id}"))
                .item_id(item_id)
                .item_seq(i as i64 + 1)
                .created_at_ms(50)
                .item_kind("message")
                .item_json(serde_json::to_string(&item).unwrap())
                .searchable_text("current in-flight turn")
                .build()
        })
        .collect();
    state
        .work_db
        .persist_coordinator_history_session(
            &CoordinatorHistorySessionInput::builder()
                .session_id(&session_id)
                .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
                .generation_id(&generation_id)
                .driver("claude")
                .source_key(&session_id)
                .started_at_ms(50)
                .build(),
            &[CoordinatorHistoryTurnInput::builder()
                .turn_uid(&live_turn_uid)
                .turn_seq(2)
                .primary_product_id(&product.id)
                .product_source(PRODUCT_SOURCE_EXPLICIT)
                .product_ids(vec![product.id.clone()])
                .started_at_ms(50)
                .ended_at_ms(60)
                .items(live_items)
                .build()],
        )
        .unwrap();

    let tagged = send_threads_rpc(
        &state,
        Some(std::process::id() as libc::pid_t),
        Op::Tag {
            thread_id: Some(thread_id.clone()),
            new_title: None,
            product_id: None,
            turn: Some("current".into()),
            link: None,
        },
    )
    .await;
    assert_eq!(tagged["type"], "coordinator_threads_result", "{tagged}");
    let CoordinatorThreadsOutcome::Updated { tagged_items, .. } =
        serde_json::from_value(tagged["outcome"].clone()).unwrap()
    else {
        panic!("expected updated: {tagged}");
    };
    assert!(tagged_items > 0, "{tagged}");
    let live_item_uids = state
        .work_db
        .coordinator_history_turn_item_uids(&live_turn_uid)
        .unwrap();
    let tags = state
        .work_db
        .coordinator_chat_item_thread_tags(&live_item_uids)
        .unwrap();
    assert!(tags.iter().any(|tag| tag.thread_ids.contains(&thread_id)));

    service.shutdown().await;
    state.shutdown_coordinator_chat().await;
}
