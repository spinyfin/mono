use super::*;
use crate::app::coordinator_chat::handle_coordinator_chat;
use async_trait::async_trait;
use boss_engine_coordinator_chat::{ChatBackend, ChatError};
use boss_protocol::{CoordinatorChatFetchOutcome, CoordinatorChatOperation, CoordinatorChatOutcome};
use tokio::io::AsyncBufReadExt;

fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id(session_id)
        .request_id("req-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

fn chat(operation: CoordinatorChatOperation) -> FrontendRequest {
    FrontendRequest::CoordinatorChat { operation }
}

fn operations() -> [CoordinatorChatOperation; 4] {
    [
        CoordinatorChatOperation::Send {
            active_thread_id: None,
            text: "hi".into(),
            client_message_id: "c1".into(),
            attachments: vec![],
        },
        CoordinatorChatOperation::Cancel,
        CoordinatorChatOperation::AnswerPermission {
            request_id: "0".into(),
            option_id: "allow-once".into(),
        },
        CoordinatorChatOperation::Fetch { after_seq: 0 },
    ]
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(
        sink.next().await.is_none(),
        "handler must send exactly one response, got a second",
    );
    response
}

#[tokio::test]
async fn app_session_is_told_the_chat_backend_is_not_running() {
    let (server_state, _dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    for operation in operations() {
        let sink = make_session_sink();
        handle_coordinator_chat(dispatch(&server_state, &sink, "session-app"), chat(operation)).await;
        match sole_response(&sink).await {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
            } => {
                assert_eq!(reason, "the chat backend is not running");
            }
            other => panic!("expected backend-not-running, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_non_app_session_is_rejected() {
    let (server_state, _dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    for operation in operations() {
        let sink = make_session_sink();
        handle_coordinator_chat(dispatch(&server_state, &sink, "session-cli"), chat(operation)).await;
        match sole_response(&sink).await {
            FrontendEvent::Error { message } => {
                assert!(
                    message.contains("only the app session"),
                    "denial must name the app-session rule, got {message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn no_app_session_is_rejected() {
    let (server_state, _dir) = test_server_state();
    let sink = make_session_sink();
    handle_coordinator_chat(
        dispatch(&server_state, &sink, "session-app"),
        chat(CoordinatorChatOperation::Fetch { after_seq: 0 }),
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::Error { message } => {
            assert!(
                message.contains("only the app session"),
                "denial must name the app-session rule, got {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

type Answer = Box<dyn Fn(&CoordinatorChatOperation) -> Result<CoordinatorChatOutcome, ChatError> + Send + Sync>;

/// A chat service that records what it was asked and answers as told.
struct FakeBackend {
    asked: StdMutex<Vec<CoordinatorChatOperation>>,
    answer: Answer,
}

impl FakeBackend {
    fn answering(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            asked: StdMutex::new(Vec::new()),
            answer,
        })
    }

    fn asked(&self) -> Vec<CoordinatorChatOperation> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChatBackend for FakeBackend {
    async fn handle_with_acceptance(
        &self,
        operation: CoordinatorChatOperation,
        on_accept: Box<dyn FnOnce() + Send>,
    ) -> Result<CoordinatorChatOutcome, ChatError> {
        let result = self.handle(operation).await;
        if matches!(result, Ok(CoordinatorChatOutcome::Sent { .. })) {
            on_accept();
        }
        result
    }

    async fn handle(&self, operation: CoordinatorChatOperation) -> Result<CoordinatorChatOutcome, ChatError> {
        let answer = (self.answer)(&operation);
        self.asked.lock().unwrap().push(operation);
        answer
    }
}

fn fetch_outcome() -> CoordinatorChatOutcome {
    CoordinatorChatOutcome::Fetch(Box::new(CoordinatorChatFetchOutcome {
        threads: Vec::new(),
        item_threads: Vec::new(),
        generation: "gen-1".to_owned(),
        items: Vec::new(),
        last_seq: 7,
        state: Default::default(),
        in_progress: None,
    }))
}

async fn app_state_with(backend: Option<Arc<FakeBackend>>) -> (Arc<ServerState>, tempfile::TempDir) {
    let (server_state, dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state.set_coordinator_chat(backend.map(|backend| backend as Arc<dyn ChatBackend>));
    (server_state, dir)
}

async fn ask(state: &Arc<ServerState>, session_id: &str, operation: CoordinatorChatOperation) -> FrontendEvent {
    let sink = make_session_sink();
    handle_coordinator_chat(dispatch(state, &sink, session_id), chat(operation)).await;
    sole_response(&sink).await
}

#[tokio::test]
async fn an_installed_chat_service_answers_each_operation() {
    let backend = FakeBackend::answering(Box::new(|operation| {
        Ok(match operation {
            CoordinatorChatOperation::Send { client_message_id, .. } => CoordinatorChatOutcome::Sent {
                client_message_id: client_message_id.clone(),
            },
            CoordinatorChatOperation::Cancel => CoordinatorChatOutcome::cancelled(std::iter::empty()),
            CoordinatorChatOperation::AnswerPermission { request_id, .. } => {
                CoordinatorChatOutcome::PermissionAnswered {
                    request_id: request_id.clone(),
                }
            }
            CoordinatorChatOperation::Fetch { .. } => fetch_outcome(),
            CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. } => {
                unreachable!("fetch_history is served directly from WorkDb")
            }
        })
    }));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    let operations = operations();
    for operation in operations.clone() {
        let expected = match &operation {
            CoordinatorChatOperation::Send { client_message_id, .. } => CoordinatorChatOutcome::Sent {
                client_message_id: client_message_id.clone(),
            },
            CoordinatorChatOperation::Cancel => CoordinatorChatOutcome::cancelled(std::iter::empty()),
            CoordinatorChatOperation::AnswerPermission { request_id, .. } => {
                CoordinatorChatOutcome::PermissionAnswered {
                    request_id: request_id.clone(),
                }
            }
            CoordinatorChatOperation::Fetch { .. } => fetch_outcome(),
            CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. } => {
                unreachable!("fetch_history is served directly from WorkDb")
            }
        };
        match ask(&state, "session-app", operation).await {
            FrontendEvent::CoordinatorChatResult { outcome } => assert_eq!(outcome, expected),
            other => panic!("expected a chat result, got {other:?}"),
        }
    }
    assert_eq!(
        backend.asked(),
        operations,
        "every operation reached the service unchanged, once"
    );
}

#[tokio::test]
async fn a_service_that_has_stopped_is_the_not_running_outcome_with_its_reason() {
    let backend = FakeBackend::answering(Box::new(|_| {
        Err(ChatError::NotRunning("the agent host went away".to_owned()))
    }));
    let (state, _dir) = app_state_with(Some(backend)).await;
    for operation in operations() {
        match ask(&state, "session-app", operation).await {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
            } => assert_eq!(reason, "the agent host went away"),
            other => panic!("expected backend-not-running, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_request_the_service_refuses_is_an_error_the_app_can_show() {
    for error in [
        ChatError::Rejected("the message is empty".to_owned()),
        ChatError::Disconnected,
    ] {
        let shown = error.to_string();
        let error = std::sync::Mutex::new(Some(error));
        let backend = FakeBackend::answering(Box::new(move |_| Err(error.lock().unwrap().take().unwrap())));
        let (state, _dir) = app_state_with(Some(backend)).await;
        match ask(&state, "session-app", CoordinatorChatOperation::Cancel).await {
            FrontendEvent::Error { message } => assert_eq!(message, format!("coordinator_chat: {shown}")),
            other => panic!("expected Error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_storage_failure_is_the_not_running_outcome() {
    let backend = FakeBackend::answering(Box::new(|_| {
        Err(ChatError::Storage("the intent log could not be written".to_owned()))
    }));
    let (state, _dir) = app_state_with(Some(backend)).await;
    match ask(&state, "session-app", CoordinatorChatOperation::Cancel).await {
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
        } => assert_eq!(reason, "the intent log could not be written"),
        other => panic!("expected backend-not-running, got {other:?}"),
    }
}

#[tokio::test]
async fn an_installed_chat_service_is_still_closed_to_every_session_but_the_app() {
    let backend = FakeBackend::answering(Box::new(|_| Ok(CoordinatorChatOutcome::cancelled(std::iter::empty()))));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    for operation in operations() {
        match ask(&state, "session-cli", operation).await {
            FrontendEvent::Error { message } => assert!(message.contains("only the app session"), "{message}"),
            other => panic!("expected Error, got {other:?}"),
        }
    }
    assert!(backend.asked().is_empty(), "the service was never reached");
}

#[tokio::test]
async fn removing_the_chat_service_goes_back_to_not_running() {
    let backend = FakeBackend::answering(Box::new(|_| Ok(CoordinatorChatOutcome::cancelled(std::iter::empty()))));
    let (state, _dir) = app_state_with(Some(backend)).await;
    state.set_coordinator_chat(None);
    match ask(&state, "session-app", CoordinatorChatOperation::Cancel).await {
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
        } => assert_eq!(reason, "the chat backend is not running"),
        other => panic!("expected backend-not-running, got {other:?}"),
    }
}

fn subscribe(topics: &[&str]) -> FrontendRequest {
    FrontendRequest::Subscribe {
        topics: topics.iter().map(|t| (*t).to_owned()).collect(),
    }
}

#[tokio::test]
async fn app_session_may_subscribe_to_the_chat_topic() {
    use crate::app::subscriptions::handle_subscribe;
    let (server_state, _dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    let sink = make_session_sink();
    handle_subscribe(
        dispatch(&server_state, &sink, "session-app"),
        subscribe(&[boss_protocol::TOPIC_COORDINATOR_CHAT]),
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::Subscribed { topics, .. } => {
            assert_eq!(topics, vec![boss_protocol::TOPIC_COORDINATOR_CHAT.to_owned()]);
        }
        other => panic!("expected Subscribed, got {other:?}"),
    }
}

#[tokio::test]
async fn non_app_and_absent_app_sessions_cannot_subscribe_to_the_chat_topic() {
    use crate::app::subscriptions::handle_subscribe;
    for register_app in [true, false] {
        for name in ["coordinator.chat", "  coordinator.chat\t"] {
            let (server_state, _dir) = test_server_state();
            if register_app {
                server_state
                    .register_app_session("session-app".into(), make_session_sink())
                    .await;
            }
            let sink = make_session_sink();
            handle_subscribe(
                dispatch(&server_state, &sink, "session-cli"),
                subscribe(&["work", name]),
            )
            .await;
            match sole_response(&sink).await {
                FrontendEvent::Error { message } => assert!(message.contains("only the app session")),
                other => panic!("expected Error, got {other:?}"),
            }
            assert!(
                server_state
                    .topic_broker
                    .subscribe("session-cli", &["work".to_owned()])
                    .await
                    == vec!["work".to_owned()],
                "a rejected subscribe must not have subscribed any topic"
            );
        }
    }
}

#[tokio::test]
async fn other_topics_are_unchanged_for_non_app_sessions() {
    use crate::app::subscriptions::handle_subscribe;
    let (server_state, _dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    let sink = make_session_sink();
    handle_subscribe(dispatch(&server_state, &sink, "session-cli"), subscribe(&["work"])).await;
    match sole_response(&sink).await {
        FrontendEvent::Subscribed { topics, .. } => assert_eq!(topics, vec!["work".to_owned()]),
        other => panic!("expected Subscribed, got {other:?}"),
    }
}

#[tokio::test]
async fn image_paths_and_typed_chip_rejections_cross_the_rpc_handler() {
    let outcome = CoordinatorChatOutcome::AttachmentsRejected {
        client_message_id: "image".into(),
        rejections: vec![boss_protocol::CoordinatorChatAttachmentRejection {
            attachment_index: 0,
            reason: boss_protocol::CoordinatorChatAttachmentRejectionReason::UnsupportedFormat,
        }],
    };
    let expected = outcome.clone();
    let backend = FakeBackend::answering(Box::new(move |_| Ok(outcome.clone())));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    let operation = CoordinatorChatOperation::Send {
        active_thread_id: None,
        text: String::new(),
        client_message_id: "image".into(),
        attachments: vec![boss_protocol::CoordinatorChatSendAttachment {
            path: "/tmp/image.dat".into(),
        }],
    };
    match ask(&state, "session-app", operation.clone()).await {
        FrontendEvent::CoordinatorChatResult { outcome } => assert_eq!(outcome, expected),
        other => panic!("expected typed rejection, got {other:?}"),
    }
    assert_eq!(backend.asked(), vec![operation]);
}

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

fn threaded_message(id: &str, seq: u64, client_id: Option<&str>) -> boss_protocol::CoordinatorChatItem {
    boss_protocol::CoordinatorChatItem {
        id: id.into(),
        seq,
        updated_seq: seq,
        ts_ms: seq * 1000,
        kind: boss_protocol::CoordinatorChatItemKind::Message(
            boss_protocol::CoordinatorChatMessageItem::builder()
                .role(if client_id.is_some() {
                    boss_protocol::CoordinatorChatMessageRole::Operator
                } else {
                    boss_protocol::CoordinatorChatMessageRole::Coordinator
                })
                .text("Cache rollout")
                .maybe_client_message_id(client_id.map(str::to_owned))
                .build(),
        ),
    }
}

#[tokio::test]
async fn coordinator_active_filter_reopens_tags_replies_and_hydrates_fetch() {
    let prompt = threaded_message("prompt-1", 1, Some("filtered-send"));
    let fetch_prompt = prompt.clone();
    let backend = FakeBackend::answering(Box::new(move |op| {
        Ok(match op {
            CoordinatorChatOperation::Send { client_message_id, .. } => CoordinatorChatOutcome::Sent {
                client_message_id: client_message_id.clone(),
            },
            CoordinatorChatOperation::Fetch { .. } => {
                let CoordinatorChatOutcome::Fetch(mut fetch) = fetch_outcome() else {
                    unreachable!()
                };
                fetch.items = vec![fetch_prompt.clone()];
                CoordinatorChatOutcome::Fetch(fetch)
            }
            _ => unreachable!(),
        })
    }));
    let (state, _dir) = app_state_with(Some(backend)).await;
    let thread = seed_thread(&state);
    assert!(
        state
            .record_selected_product("session-app", Some(thread.primary_product_id.clone()))
            .await
    );
    state
        .work_db
        .set_coordinator_thread_closed(&thread.id, true, 2)
        .unwrap();
    let send = CoordinatorChatOperation::Send {
        text: "continue".into(),
        client_message_id: "filtered-send".into(),
        attachments: Vec::new(),
        active_thread_id: Some(thread.id.clone()),
    };
    assert!(matches!(
        ask(&state, "session-app", send).await,
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::Sent { .. }
        }
    ));
    assert_eq!(
        state
            .work_db
            .get_coordinator_thread(&thread.id)
            .unwrap()
            .unwrap()
            .status,
        boss_protocol::CoordinatorThreadStatus::Active
    );
    // The live worker is the only writer; sending never fetches or archives.
    let (mut archive, worker) = crate::app::coordinator_history::LiveHistoryArchiver::new(state.clone(), "gen-1");
    archive.replace_items(vec![prompt.clone()]);
    drop(archive);
    worker.await.unwrap();
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 50)
        .unwrap();
    assert_eq!(page.items[0].item.id, "prompt-1");
    assert_eq!(page.item_threads[0].thread_ids, vec![thread.id.clone()]);
    // Simulate recovery: the durable prompt badge carries attribution to a later reply.
    state
        .coordinator
        .chat
        .lock()
        .unwrap()
        .send_threads
        .remove("filtered-send");
    let (mut archive, worker) = crate::app::coordinator_history::LiveHistoryArchiver::new(state.clone(), "gen-1");
    archive.replace_items(vec![prompt, threaded_message("reply-1", 2, None)]);
    drop(archive);
    worker.await.unwrap();
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 50)
        .unwrap();
    assert_eq!(
        page.items.iter().map(|item| item.item.id.as_str()).collect::<Vec<_>>(),
        vec!["prompt-1", "reply-1"]
    );
    let FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::Fetch(fetch),
    } = ask(&state, "session-app", CoordinatorChatOperation::Fetch { after_seq: 0 }).await
    else {
        panic!("expected fetch");
    };
    assert_eq!(fetch.threads[0].id, thread.id);
    assert_eq!(fetch.item_threads[0].thread_ids, vec![thread.id]);
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREADS_FLAG, false)
        .unwrap();
    let FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::Fetch(fetch),
    } = ask(&state, "session-app", CoordinatorChatOperation::Fetch { after_seq: 0 }).await
    else {
        panic!("expected fetch");
    };
    assert!(fetch.threads.is_empty() && fetch.item_threads.is_empty());
    let FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::History(page),
    } = ask(
        &state,
        "session-app",
        CoordinatorChatOperation::FetchHistory {
            before_cursor: None,
            product_id: None,
            thread_id: Some("thr_test".into()),
            limit: 50,
        },
    )
    .await
    else {
        panic!("expected history");
    };
    assert!(page.items.is_empty());
    let FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::History(page),
    } = ask(
        &state,
        "session-app",
        CoordinatorChatOperation::FetchHistory {
            before_cursor: None,
            product_id: None,
            thread_id: None,
            limit: 50,
        },
    )
    .await
    else {
        panic!("expected history");
    };
    assert_eq!(page.items.len(), 2);
    assert!(page.item_threads.is_empty());
}

#[tokio::test]
async fn coordinator_rejected_send_does_not_reopen_thread_and_stale_filter_reaches_backend() {
    let backend = FakeBackend::answering(Box::new(|_| Err(ChatError::Rejected("rejected".into()))));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    let thread = seed_thread(&state);
    state
        .work_db
        .set_coordinator_thread_closed(&thread.id, true, 2)
        .unwrap();
    for id in ["unknown", thread.id.as_str()] {
        let reply = ask(
            &state,
            "session-app",
            CoordinatorChatOperation::Send {
                text: "continue".into(),
                client_message_id: "rejected".into(),
                attachments: Vec::new(),
                active_thread_id: Some(id.into()),
            },
        )
        .await;
        assert!(matches!(reply, FrontendEvent::Error { .. }));
    }
    assert_eq!(backend.asked().len(), 2);
    assert!(matches!(
        &backend.asked()[0],
        CoordinatorChatOperation::Send {
            active_thread_id: None,
            ..
        }
    ));
    assert_eq!(
        state
            .work_db
            .get_coordinator_thread(&thread.id)
            .unwrap()
            .unwrap()
            .status,
        boss_protocol::CoordinatorThreadStatus::Closed
    );
    assert!(
        state
            .coordinator
            .chat
            .lock()
            .unwrap()
            .send_threads
            .snapshot()
            .is_empty()
    );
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
    .expect("thread RPC response")
}

#[tokio::test]
async fn coordinator_thread_socket_rpcs_serve_without_backend_publish_and_enforce_kill_switch() {
    let (state, _dir) = test_server_state();
    let thread = seed_thread(&state);
    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    let list =
        serde_json::json!({"type": "coordinator_chat", "op": "list_threads", "product_id": thread.primary_product_id});
    let (denied, _) = thread_socket_request(&mut reader, &mut writer, "denied", list.clone()).await;
    assert_eq!(denied["type"], "error");
    thread_socket_request(
        &mut reader,
        &mut writer,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    thread_socket_request(
        &mut reader,
        &mut writer,
        "subscribe",
        serde_json::json!({"type": "subscribe", "topics": [boss_protocol::TOPIC_COORDINATOR_CHAT]}),
    )
    .await;
    thread_socket_request(
        &mut reader,
        &mut writer,
        "select",
        serde_json::json!({"type": "report_selected_product", "product_id": thread.primary_product_id}),
    )
    .await;
    let (selected, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "selected",
        serde_json::json!({"type": "coordinator_chat", "op": "list_threads"}),
    )
    .await;
    assert_eq!(selected["outcome"]["threads"][0]["id"], thread.id);
    let (listed, _) = thread_socket_request(&mut reader, &mut writer, "list", list.clone()).await;
    assert_eq!(listed["outcome"]["threads"][0]["id"], thread.id);
    let (closed, pushed) = thread_socket_request(
        &mut reader,
        &mut writer,
        "close",
        serde_json::json!({"type": "coordinator_chat", "op": "close_thread", "thread_id": thread.id}),
    )
    .await;
    assert_eq!(closed["outcome"]["threads"][0]["status"], "closed");
    assert!(
        pushed
            .iter()
            .any(|p| p["event"]["update"]["type"] == "threads"
                && p["event"]["update"]["upserted"][0]["status"] == "closed"),
        "{pushed:?}"
    );
    let (hidden, _) = thread_socket_request(&mut reader, &mut writer, "open-only", list.clone()).await;
    assert!(hidden["outcome"]["threads"].as_array().unwrap().is_empty());
    let mut closed_list = list.clone();
    closed_list["include_closed"] = true.into();
    closed_list["search"] = "CACHE".into();
    let (visible, _) = thread_socket_request(&mut reader, &mut writer, "closed-list", closed_list).await;
    assert_eq!(visible["outcome"]["threads"][0]["id"], thread.id);
    let (reopened, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "reopen",
        serde_json::json!({"type": "coordinator_chat", "op": "reopen_thread", "thread_id": thread.id}),
    )
    .await;
    assert_eq!(reopened["outcome"]["threads"][0]["status"], "active");
    let (seen, _) = thread_socket_request(&mut reader, &mut writer, "seen", serde_json::json!({"type": "coordinator_chat", "op": "mark_thread_seen", "thread_id": thread.id, "seen_ts_ms": 100})).await;
    assert_eq!(seen["outcome"]["threads"][0]["last_seen_at"], 100);
    let (missing, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "missing",
        serde_json::json!({"type": "coordinator_chat", "op": "close_thread", "thread_id": "unknown"}),
    )
    .await;
    assert_eq!(missing["type"], "error");
    let (_, pushed) = thread_socket_request(&mut reader, &mut writer, "disable", serde_json::json!({"type": "set_feature_flag", "name": boss_feature_flags::COORDINATOR_THREADS_FLAG, "enabled": false})).await;
    assert!(
        pushed.iter().any(|p| p["event"]["update"]["threads_enabled"] == false),
        "{pushed:?}"
    );
    let (disabled, _) = thread_socket_request(&mut reader, &mut writer, "disabled-list", list).await;
    assert_eq!(disabled["outcome"]["threads_enabled"], false);
    assert!(disabled["outcome"]["threads"].as_array().unwrap().is_empty());
    let (refused, _) = thread_socket_request(
        &mut reader,
        &mut writer,
        "disabled-close",
        serde_json::json!({"type": "coordinator_chat", "op": "close_thread", "thread_id": thread.id}),
    )
    .await;
    assert_eq!(refused["type"], "error");
    assert_eq!(
        state
            .work_db
            .get_coordinator_thread(&thread.id)
            .unwrap()
            .unwrap()
            .status,
        boss_protocol::CoordinatorThreadStatus::Active
    );
    drop(writer);
    tokio::time::timeout(std::time::Duration::from_secs(5), connection)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn coordinator_duplicate_send_preserves_binding_and_disabled_send_uses_original_backend() {
    let backend = FakeBackend::answering(Box::new(|_| Err(ChatError::Rejected("upgrade in progress".into()))));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    let thread = seed_thread(&state);
    state
        .coordinator
        .chat
        .lock()
        .unwrap()
        .send_threads
        .record("accepted".into(), thread.id.clone());
    let send = CoordinatorChatOperation::Send {
        text: "retry".into(),
        client_message_id: "accepted".into(),
        attachments: Vec::new(),
        active_thread_id: Some(thread.id.clone()),
    };
    assert!(matches!(
        ask(&state, "session-app", send.clone()).await,
        FrontendEvent::Error { .. }
    ));
    assert_eq!(
        state
            .coordinator
            .chat
            .lock()
            .unwrap()
            .send_threads
            .snapshot()
            .get("accepted"),
        Some(&thread.id)
    );
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREADS_FLAG, false)
        .unwrap();
    ask(&state, "session-app", send).await;
    assert!(matches!(
        backend.asked().last(),
        Some(CoordinatorChatOperation::Send {
            active_thread_id: None,
            ..
        })
    ));
}

#[tokio::test]
async fn coordinator_disabled_history_sends_without_filter() {
    let backend = FakeBackend::answering(Box::new(|op| {
        let CoordinatorChatOperation::Send {
            client_message_id,
            active_thread_id,
            ..
        } = op
        else {
            unreachable!()
        };
        assert!(active_thread_id.is_none());
        Ok(CoordinatorChatOutcome::Sent {
            client_message_id: client_message_id.clone(),
        })
    }));
    let (state, _dir) = app_state_with(Some(backend)).await;
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG, false)
        .unwrap();
    assert!(matches!(
        ask(
            &state,
            "session-app",
            CoordinatorChatOperation::Send {
                text: "hello".into(),
                client_message_id: "disabled-history".into(),
                attachments: Vec::new(),
                active_thread_id: Some("stale".into()),
            }
        )
        .await,
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::Sent { .. }
        }
    ));
}

#[tokio::test]
async fn coordinator_cancel_returns_drafts_without_thread_bindings() {
    let backend = FakeBackend::answering(Box::new(|op| {
        Ok(match op {
            CoordinatorChatOperation::Cancel => CoordinatorChatOutcome::Cancelled {
                returned_to_composer: vec![boss_protocol::CoordinatorChatReturnedDraft {
                    client_message_id: Some("queued".into()),
                    text: "draft".into(),
                    images: Vec::new(),
                }],
            },
            CoordinatorChatOperation::Send { client_message_id, .. } => CoordinatorChatOutcome::Sent {
                client_message_id: client_message_id.clone(),
            },
            _ => unreachable!(),
        })
    }));
    let (state, _dir) = app_state_with(Some(backend)).await;
    let thread = seed_thread(&state);
    for filter in [Some(thread.id.clone()), None] {
        state
            .coordinator
            .chat
            .lock()
            .unwrap()
            .send_threads
            .record("queued".into(), "abandoned".into());
        ask(&state, "session-app", CoordinatorChatOperation::Cancel).await;
        assert!(
            !state
                .coordinator
                .chat
                .lock()
                .unwrap()
                .send_threads
                .snapshot()
                .contains_key("queued")
        );
        ask(
            &state,
            "session-app",
            CoordinatorChatOperation::Send {
                text: "draft".into(),
                client_message_id: "queued".into(),
                attachments: Vec::new(),
                active_thread_id: filter.clone(),
            },
        )
        .await;
        assert_eq!(
            state
                .coordinator
                .chat
                .lock()
                .unwrap()
                .send_threads
                .snapshot()
                .get("queued"),
            filter.as_ref()
        );
    }
}

#[tokio::test]
async fn coordinator_overlay_failure_preserves_live_fetch() {
    let backend = FakeBackend::answering(Box::new(|_| Ok(fetch_outcome())));
    let (state, _dir) = app_state_with(Some(backend)).await;
    // A missing database parent makes even opening the optional overlay fail.
    std::fs::remove_file(state.work_db.path()).unwrap();
    std::fs::create_dir(state.work_db.path()).unwrap();
    let result = ask(&state, "session-app", CoordinatorChatOperation::Fetch { after_seq: 0 }).await;
    let FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::Fetch(fetch),
    } = result
    else {
        panic!("overlay failure must preserve Fetch");
    };
    assert!(fetch.threads.is_empty() && fetch.item_threads.is_empty());
}

#[tokio::test]
async fn coordinator_filtered_send_cannot_overwrite_newer_live_history() {
    let prompt = threaded_message("prompt-1", 1, Some("filtered-send"));
    let stale = threaded_message("reply", 2, None);
    let backend = FakeBackend::answering(Box::new(move |op| {
        Ok(match op {
            CoordinatorChatOperation::Send { client_message_id, .. } => CoordinatorChatOutcome::Sent {
                client_message_id: client_message_id.clone(),
            },
            CoordinatorChatOperation::Fetch { .. } => {
                let CoordinatorChatOutcome::Fetch(mut fetch) = fetch_outcome() else {
                    unreachable!()
                };
                fetch.items = vec![stale.clone()];
                CoordinatorChatOutcome::Fetch(fetch)
            }
            _ => unreachable!(),
        })
    }));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    let thread = seed_thread(&state);
    let mut newer = threaded_message("reply", 2, None);
    if let boss_protocol::CoordinatorChatItemKind::Message(message) = &mut newer.kind {
        message.text = "completed newer reply".into();
    }
    newer.updated_seq = 3;
    let (mut archive, worker) = crate::app::coordinator_history::LiveHistoryArchiver::new(state.clone(), "gen-1");
    archive.replace_items(vec![prompt, newer]);
    drop(archive);
    worker.await.unwrap();
    // The newer version is already committed when a send could fetch the stale
    // snapshot. No second writer is allowed to archive that snapshot.
    ask(
        &state,
        "session-app",
        CoordinatorChatOperation::Send {
            text: "continue".into(),
            client_message_id: "filtered-send".into(),
            attachments: Vec::new(),
            active_thread_id: Some(thread.id),
        },
    )
    .await;
    assert_eq!(backend.asked().len(), 1);
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, None, 50)
        .unwrap();
    let reply = page.items.iter().find(|item| item.item.id == "reply").unwrap();
    let boss_protocol::CoordinatorChatItemKind::Message(message) = &reply.item.kind else {
        panic!("message")
    };
    assert_eq!(message.text, "completed newer reply");
}

#[tokio::test]
async fn coordinator_recovered_duplicate_keeps_closed_thread_and_durable_attribution() {
    use boss_engine_coordinator_chat::{ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig};
    let (state, _dir) = app_state_with(None).await;
    let thread = seed_thread(&state);
    let mut other = thread.clone();
    other.id = "thr_other".into();
    state.work_db.save_coordinator_thread(&other).unwrap();
    let host_dir = tempfile::Builder::new().prefix("dup").tempdir().unwrap();
    let generation = GenerationStore::new(host_dir.path().join("chat")).create().unwrap();
    let initial = boss_engine_coordinator_chat_mock_host::session_established_records("recovered-session");
    let wire = initial
        .iter()
        .map(|record| serde_json::to_string(record).unwrap() + "\n")
        .collect::<String>();
    std::fs::write(generation.wire_path(), wire).unwrap();
    std::fs::write(generation.dir().join("setup-complete"), b"").unwrap();
    let host = boss_engine_coordinator_chat_mock_host::MockHost::start(
        host_dir.path(),
        generation.wire_path(),
        initial,
        false,
    );
    let config = || ServiceConfig {
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        generation: generation.clone(),
        redactor: CredentialRedactor::none(),
        tuning: Default::default(),
    };
    let service = ChatService::start(config()).await.unwrap();
    state.set_coordinator_chat(Some(Arc::new(service.clone())));
    let mut pushes = service.subscribe();
    let send = |filter| CoordinatorChatOperation::Send {
        text: "continue".into(),
        client_message_id: "recovered".into(),
        attachments: Vec::new(),
        active_thread_id: Some(filter),
    };
    assert!(matches!(
        ask(&state, "session-app", send(thread.id.clone())).await,
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::Sent { .. }
        }
    ));
    host.wait_for_prompt_count(1).await;
    let (mut archive, worker) =
        crate::app::coordinator_history::LiveHistoryArchiver::new(state.clone(), generation.id());
    let items = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let fetch = service.fetch(0).await.unwrap();
            if fetch.items.iter().any(|item| matches!(&item.kind,
                boss_protocol::CoordinatorChatItemKind::Message(message) if message.client_message_id.as_deref() == Some("recovered"))) {
                break fetch.items;
            }
            pushes.recv().await.unwrap();
        }
    }).await.expect("prompt echo must reach the reducer before archival");
    archive.replace_items(items);
    drop(archive);
    worker.await.unwrap();
    state
        .work_db
        .set_coordinator_thread_closed(&thread.id, true, 2)
        .unwrap();
    state.coordinator.chat.lock().unwrap().send_threads.remove("recovered");
    service.shutdown().await;
    let recovered = ChatService::start(config()).await.unwrap();
    state.set_coordinator_chat(Some(Arc::new(recovered.clone())));
    for filter in [thread.id.clone(), other.id.clone()] {
        assert!(matches!(
            ask(&state, "session-app", send(filter)).await,
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::Sent { .. }
            }
        ));
        assert_eq!(
            state
                .work_db
                .get_coordinator_thread(&thread.id)
                .unwrap()
                .unwrap()
                .status,
            boss_protocol::CoordinatorThreadStatus::Closed
        );
        assert!(
            state
                .coordinator
                .chat
                .lock()
                .unwrap()
                .send_threads
                .snapshot()
                .is_empty()
        );
    }
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 50)
        .unwrap();
    assert!(!page.items.is_empty());
    assert!(
        page.item_threads
            .iter()
            .all(|item| item.thread_ids == vec![thread.id.clone()])
    );
    assert!(
        state
            .work_db
            .fetch_coordinator_thread_history_page(None, None, Some(&other.id), 50)
            .unwrap()
            .items
            .is_empty()
    );
    recovered.shutdown().await;
}

#[tokio::test]
async fn coordinator_missing_thread_tag_does_not_abort_other_turns() {
    let (state, _dir) = app_state_with(None).await;
    let thread = seed_thread(&state);
    {
        let mut slot = state.coordinator.chat.lock().unwrap();
        slot.send_threads.record("deleted".into(), "missing-thread".into());
        slot.send_threads.record("valid".into(), thread.id.clone());
    }
    let (mut archive, worker) = crate::app::coordinator_history::LiveHistoryArchiver::new(state.clone(), "gen-1");
    archive.replace_items(vec![
        threaded_message("prompt-1", 1, Some("deleted")),
        threaded_message("prompt-2", 2, Some("valid")),
    ]);
    drop(archive);
    worker.await.unwrap();
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 50)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].item.id, "prompt-2");
    assert_eq!(
        state
            .work_db
            .fetch_coordinator_thread_history_page(None, None, None, 50)
            .unwrap()
            .items
            .len(),
        2
    );
}
