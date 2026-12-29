use super::*;
use crate::app::coordinator_chat::handle_coordinator_chat;
use async_trait::async_trait;
use boss_engine_coordinator_chat::{ActiveThreadFilter, ChatBackend, ChatError};
use boss_engine_test_support::frontend::{seed_thread, thread_socket_request};
use boss_protocol::{CoordinatorChatFetchOutcome, CoordinatorChatOperation, CoordinatorChatOutcome};
use tokio::io::AsyncBufReadExt;

fn dispatch(state: &TestServer, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
    state.dispatch_ctx(sink, session_id, "req-1")
}

fn chat(operation: CoordinatorChatOperation) -> FrontendRequest {
    FrontendRequest::CoordinatorChat { operation }
}

fn operations() -> [CoordinatorChatOperation; 5] {
    [
        CoordinatorChatOperation::Send {
            active_thread_id: None,
            queue_only: false,
            text: "hi".into(),
            client_message_id: "c1".into(),
            attachments: vec![],
        },
        CoordinatorChatOperation::Cancel,
        CoordinatorChatOperation::WithdrawMessage {
            generation: "gen-1".into(),
            client_message_id: "c1".into(),
        },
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
    filters: StdMutex<Vec<Option<ActiveThreadFilter>>>,
    answer: Answer,
}

impl FakeBackend {
    fn answering(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            asked: StdMutex::new(Vec::new()),
            filters: StdMutex::new(Vec::new()),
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
        thread_filter: Option<ActiveThreadFilter>,
        on_accept: Box<dyn FnOnce() + Send>,
    ) -> Result<CoordinatorChatOutcome, ChatError> {
        self.filters.lock().unwrap().push(thread_filter);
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
        message_queue: None,
        threads: Vec::new(),
        item_threads: Vec::new(),
        generation: "gen-1".to_owned(),
        items: Vec::new(),
        last_seq: 7,
        state: Default::default(),
        in_progress: None,
        clear: Some(Default::default()),
    }))
}

async fn app_state_with(backend: Option<Arc<FakeBackend>>) -> (TestServer, tempfile::TempDir) {
    let (server_state, dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state.set_coordinator_chat(backend.map(|backend| backend as Arc<dyn ChatBackend>));
    (server_state, dir)
}

async fn ask(state: &TestServer, session_id: &str, operation: CoordinatorChatOperation) -> FrontendEvent {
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
            CoordinatorChatOperation::WithdrawMessage {
                generation,
                client_message_id,
            } => CoordinatorChatOutcome::MessageWithdrawal {
                generation: generation.clone(),
                client_message_id: client_message_id.clone(),
                status: boss_protocol::CoordinatorChatWithdrawalStatus::Withdrawn,
            },
            CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. }
            | CoordinatorChatOperation::SetCleared { .. } => {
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
            CoordinatorChatOperation::WithdrawMessage {
                generation,
                client_message_id,
            } => CoordinatorChatOutcome::MessageWithdrawal {
                generation: generation.clone(),
                client_message_id: client_message_id.clone(),
                status: boss_protocol::CoordinatorChatWithdrawalStatus::Withdrawn,
            },
            CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. }
            | CoordinatorChatOperation::SetCleared { .. } => {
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
        queue_only: false,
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
    let thread = seed_thread(&state.work_db);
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
        queue_only: false,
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
    let (mut archive, worker) = crate::app::coordinator_history::live_history_archiver(&state, "gen-1");
    archive.thread_bindings([("prompt-1".to_owned(), thread.id.clone())].into());
    archive.replace_items(vec![prompt.clone()]);
    drop(archive);
    worker.await.unwrap();
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 50)
        .unwrap();
    assert_eq!(page.items[0].item.id, "prompt-1");
    assert_eq!(page.item_threads[0].thread_ids, vec![thread.id.clone()]);
    // With no recovered binding, the durable prompt badge still carries
    // attribution to a later reply.
    let (mut archive, worker) = crate::app::coordinator_history::live_history_archiver(&state, "gen-1");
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
    let thread = seed_thread(&state.work_db);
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
                queue_only: false,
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
            queue_only: false,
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
}

#[tokio::test]
async fn coordinator_thread_socket_rpcs_serve_without_backend_publish_and_enforce_kill_switch() {
    let (state, _dir) = test_server_state();
    let thread = seed_thread(&state.work_db);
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
async fn disabling_hide_until_named_pushes_seed_threads_to_connected_app() {
    let (state, _dir) = test_server_state();
    let mut seed = seed_thread(&state.work_db);
    seed.title_source = "seed".to_owned();
    state.work_db.save_coordinator_thread(&seed).unwrap();
    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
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
    let list =
        serde_json::json!({"type": "coordinator_chat", "op": "list_threads", "product_id": seed.primary_product_id});
    let (hidden, _) = thread_socket_request(&mut reader, &mut writer, "hidden-list", list.clone()).await;
    assert!(hidden["outcome"]["threads"].as_array().unwrap().is_empty());

    let (_, pushed) = thread_socket_request(
        &mut reader,
        &mut writer,
        "show-seeds",
        serde_json::json!({
            "type": "set_feature_flag",
            "name": boss_feature_flags::COORDINATOR_THREAD_HIDE_UNTIL_NAMED_FLAG,
            "enabled": false,
        }),
    )
    .await;
    assert!(
        pushed.iter().any(|p| {
            p["event"]["update"]["type"] == "threads"
                && p["event"]["update"]["upserted"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["id"] == seed.id))
        }),
        "disabling hide_until_named must push hidden seed rows immediately: {pushed:?}"
    );
    let (visible, _) = thread_socket_request(&mut reader, &mut writer, "visible-list", list).await;
    assert!(
        visible["outcome"]["threads"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == seed.id)),
        "{visible:?}"
    );
    drop(writer);
    tokio::time::timeout(std::time::Duration::from_secs(5), connection)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn coordinator_send_resolves_filter_context_and_disabled_send_drops_it() {
    let backend = FakeBackend::answering(Box::new(|_| Err(ChatError::Rejected("upgrade in progress".into()))));
    let (state, _dir) = app_state_with(Some(backend.clone())).await;
    let thread = seed_thread(&state.work_db);
    let send = CoordinatorChatOperation::Send {
        text: "retry".into(),
        client_message_id: "accepted".into(),
        attachments: Vec::new(),
        active_thread_id: Some(thread.id.clone()),
        queue_only: false,
    };
    assert!(matches!(
        ask(&state, "session-app", send.clone()).await,
        FrontendEvent::Error { .. }
    ));
    let filters = backend.filters.lock().unwrap().clone();
    let filter = filters[0].as_ref().expect("filter context");
    assert_eq!(filter.thread_id, thread.id);
    assert_eq!(filter.title, thread.title);
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREADS_FLAG, false)
        .unwrap();
    ask(&state, "session-app", send).await;
    assert!(matches!(
        backend.asked().last(),
        Some(CoordinatorChatOperation::Send {
            active_thread_id: None,
            queue_only: false,
            ..
        })
    ));
    assert_eq!(backend.filters.lock().unwrap().last(), Some(&None));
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
                queue_only: false,
            }
        )
        .await,
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::Sent { .. }
        }
    ));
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
    let thread = seed_thread(&state.work_db);
    let mut newer = threaded_message("reply", 2, None);
    if let boss_protocol::CoordinatorChatItemKind::Message(message) = &mut newer.kind {
        message.text = "completed newer reply".into();
    }
    newer.updated_seq = 3;
    let (mut archive, worker) = crate::app::coordinator_history::live_history_archiver(&state, "gen-1");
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
            queue_only: false,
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
    let thread = seed_thread(&state.work_db);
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
        queue_only: false,
    };
    assert!(matches!(
        ask(&state, "session-app", send(thread.id.clone())).await,
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::Sent { .. }
        }
    ));
    host.wait_for_prompt_count(1).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while service.thread_bindings().await.unwrap().by_prompt_item.is_empty() {
            pushes.recv().await.unwrap();
        }
    })
    .await
    .expect("prompt echo must reach the reducer");
    state
        .work_db
        .set_coordinator_thread_closed(&thread.id, true, 2)
        .unwrap();
    // Restart before anything has been archived: only the generation's files
    // know which thread the send belongs to.
    service.shutdown().await;
    let recovered = ChatService::start(config()).await.unwrap();

    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    for (id, request) in [
        ("register", serde_json::json!({"type": "register_app_session"})),
        (
            "subscribe",
            serde_json::json!({"type": "subscribe", "topics": [boss_protocol::TOPIC_COORDINATOR_CHAT]}),
        ),
    ] {
        thread_socket_request(&mut reader, &mut writer, id, request).await;
    }
    {
        let guard = state.coordinator.tmux_lock.lock().await;
        state.install_coordinator_chat_service(recovered.clone(), &guard).await;
    }
    let tagged = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            let tags = &frame["payload"]["event"]["update"]["item_threads"];
            if tags.as_array().is_some_and(|tags| !tags.is_empty()) {
                return tags.clone();
            }
        }
    })
    .await
    .expect("live push must expose the recovered tags");
    assert_eq!(tagged[0]["thread_ids"], serde_json::json!([thread.id]));
    connection.abort();
    let _ = connection.await;
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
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
    let thread = seed_thread(&state.work_db);
    let (mut archive, worker) = crate::app::coordinator_history::live_history_archiver(&state, "gen-1");
    archive.thread_bindings(
        [
            ("prompt-1".to_owned(), "missing-thread".to_owned()),
            ("prompt-2".to_owned(), thread.id.clone()),
        ]
        .into(),
    );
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

/// A started opencode execution, its journal path, the file its launch
/// credential is kept in, and its optional throttle sidecar path.
fn opencode_run_for(
    state: &TestServer,
    driver_slug: &str,
) -> (
    String,
    std::path::PathBuf,
    std::path::PathBuf,
    Option<std::path::PathBuf>,
) {
    let product = create_test_product(&state.work_db);
    let chore = boss_work_db::test_support::create_test_chore(&state.work_db, product.id, "Watch me");
    let execution = boss_work_db::test_support::create_execution_started_now(&state.work_db, &chore.id);
    let driver = boss_engine_driver::DriverRegistry::shared()
        .require_for_runtime_state(
            driver_slug,
            Some(&boss_protocol::DriverRuntimeState::new(
                serde_json::json!({"harness": "opencode"}),
            )),
        )
        .unwrap();
    state
        .work_db
        .record_execution_launch_config(
            &execution,
            driver_slug,
            driver.descriptor().model_menu.engine_default,
            None,
        )
        .unwrap();
    let runtime = boss_protocol::DriverRuntimeState::new(serde_json::json!({"harness": "opencode"}));
    state
        .work_db
        .set_driver_runtime_state(&execution, Some(&runtime))
        .unwrap();
    let Some(boss_engine_driver::PaneConversation::ConversationFeed {
        journal: Some(journal),
        throttle_events,
        launch_credential: Some(credential),
    }) = driver.pane_conversation(&execution)
    else {
        panic!("an opencode run serves a conversation feed");
    };
    (execution, journal, credential, throttle_events)
}

fn opencode_run(state: &TestServer) -> (String, std::path::PathBuf, std::path::PathBuf) {
    let (execution, journal, credential, _) = opencode_run_for(state, "bedrock");
    (execution, journal, credential)
}

#[tokio::test]
async fn openrouter_conversation_loads_without_throttle_sidecar_and_redacts_keys() {
    let (state, _dir) = test_server_state();
    let (execution, journal, credential, throttle_events) = opencode_run_for(&state, "openrouter");
    assert!(
        throttle_events.is_none(),
        "OpenRouter must not have a Bedrock throttle sidecar"
    );
    let launch_key = "openrouter-launch-canary-1234567890";
    let replaced_key = "openrouter-replaced-canary-0987654321";
    for path in [&journal, &credential] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    std::fs::write(&credential, launch_key).unwrap();

    // Save a replaced OpenRouter key in the app's credential store file (inside
    // the hermetic test HOME). Remove it on drop so sibling tests are clean.
    let key_store = boss_engine_driver::openrouter_credentials::key_store_path().expect("openrouter key store path");
    std::fs::create_dir_all(key_store.parent().unwrap()).unwrap();
    let prior_key = std::fs::read(&key_store).ok();
    std::fs::write(&key_store, replaced_key).unwrap();
    struct RestoreKey {
        path: std::path::PathBuf,
        prior: Option<Vec<u8>>,
    }
    impl Drop for RestoreKey {
        fn drop(&mut self) {
            match &self.prior {
                Some(bytes) => {
                    let _ = std::fs::write(&self.path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }
    let _restore = RestoreKey {
        path: key_store,
        prior: prior_key,
    };

    let records = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/prompt",
            "params": {"sessionId": "ses_or", "prompt": [{"type": "text", "text": format!("brief with {launch_key} and {replaced_key}")}]}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "ses_or", "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking through it"}}}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "ses_or", "update": {"sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "bash", "kind": "execute", "status": "completed", "rawInput": {"command": "ls"}, "rawOutput": {"output": "ok"}}}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "ses_or", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done"}}}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
    ];
    let mut journal_text = String::new();
    for (idx, line) in records.iter().enumerate() {
        let dir = if idx == 0 { "to_agent" } else { "from_agent" };
        let record = serde_json::json!({"seq": idx + 1, "ts_ms": idx + 1, "dir": dir, "line": line.to_string()});
        journal_text.push_str(&format!("{record}\n"));
    }
    std::fs::write(&journal, journal_text).unwrap();

    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    thread_socket_request(
        &mut reader,
        &mut writer,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;

    for (label, finish) in [("live", false), ("finished", true)] {
        if finish {
            state.work_db.cancel_execution(&execution).unwrap();
        }
        let read = serde_json::json!({"type": "worker_conversation", "run_id": execution});
        let (page, _) = thread_socket_request(&mut reader, &mut writer, label, read).await;
        assert!(page["view"]["unavailable"].is_null(), "{label}: {page}");
        let serialized = page["view"]["items"].to_string();
        assert!(serialized.contains("brief with"), "{label}: {page}");
        assert!(serialized.contains("thinking through it"), "{label}: {page}");
        assert!(serialized.contains("call-1"), "{label}: {page}");
        assert!(serialized.contains("done"), "{label}: {page}");
        assert!(!serialized.contains("Rate limited by Bedrock"), "{label}: {page}");
        assert!(
            serialized.contains("[redacted]") && !serialized.contains(launch_key) && !serialized.contains(replaced_key),
            "{label}: {page}"
        );
    }
    connection.abort();
}

#[tokio::test]
async fn a_finished_runs_launch_credential_stays_redacted_after_rotation() {
    let (state, _dir) = test_server_state();
    let (execution, journal, credential) = opencode_run(&state);
    // The Settings token is some other value by now.
    let launched = "launch-token-before-rotation";
    for path in [&journal, &credential] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    std::fs::write(&credential, launched).unwrap();
    let prompt = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/prompt",
        "params": {"sessionId": "s", "prompt": [{"type": "text", "text": format!("use {launched}")}]}});
    let record = serde_json::json!({"seq": 1, "ts_ms": 1, "dir": "to_agent", "line": prompt.to_string()});
    std::fs::write(&journal, format!("{record}\n")).unwrap();
    state.work_db.cancel_execution(&execution).unwrap();

    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    thread_socket_request(
        &mut reader,
        &mut writer,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    let read = serde_json::json!({"type": "worker_conversation", "run_id": execution});
    let (page, _) = thread_socket_request(&mut reader, &mut writer, "read", read).await;
    let items = page["view"]["items"].to_string();
    assert!(items.contains("[redacted]") && !items.contains(launched), "{page}");
    connection.abort();
}

#[tokio::test]
async fn worker_conversation_is_app_only_and_follows_the_runs_journal() {
    use std::io::Write as _;

    let (state, _dir) = test_server_state();
    let (execution, journal, _) = opencode_run(&state);
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(&journal).unwrap();
    let mut append = |seq: u64, dir: &str, line: serde_json::Value| {
        let record = serde_json::json!({"seq": seq, "ts_ms": seq, "dir": dir, "line": line.to_string()});
        writeln!(file, "{record}").unwrap();
    };
    append(
        1,
        "to_agent",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/prompt",
            "params": {"sessionId": "s", "prompt": [{"type": "text", "text": "the brief"}]}}),
    );

    let (engine, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, state.clone(), None));
    let (reader, mut writer) = client.into_split();
    let mut reader = tokio::io::BufReader::new(reader).lines();
    let read = serde_json::json!({"type": "worker_conversation", "run_id": execution});
    let topic = boss_protocol::worker_conversation_topic(&execution);
    let subscribe = serde_json::json!({"type": "subscribe", "topics": [topic]});
    for (id, request) in [("denied-read", &read), ("denied-subscribe", &subscribe)] {
        let (denied, _) = thread_socket_request(&mut reader, &mut writer, id, request.clone()).await;
        assert_eq!(denied["type"], "error", "{id}: {denied}");
    }
    thread_socket_request(
        &mut reader,
        &mut writer,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    thread_socket_request(&mut reader, &mut writer, "subscribe", subscribe).await;
    let (page, mut pushed) = thread_socket_request(&mut reader, &mut writer, "read", read.clone()).await;
    assert!(page["view"]["items"].to_string().contains("the brief"), "{page}");

    append(
        2,
        "from_agent",
        serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "on it"}}}}),
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !pushed.iter().any(|push| push.to_string().contains("on it")) {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            pushed.push(frame["payload"].clone());
        }
    })
    .await
    .expect("the new message is pushed to the subscriber");

    state
        .feature_flags
        .set(boss_feature_flags::WORKER_CONVERSATION_FEED_FLAG, false)
        .unwrap();
    let (off, _) = thread_socket_request(&mut reader, &mut writer, "off", read).await;
    assert!(off["view"]["unavailable"].is_string(), "{off}");
    connection.abort();
}

#[tokio::test]
async fn live_states_withhold_the_feed_mark_when_the_feed_is_off() {
    let (state, _dir) = test_server_state();
    state.live_worker_states.register_spawn_with_capabilities(
        1,
        "exec_feed",
        "ergo",
        0,
        None,
        false,
        boss_engine_runtime::live_worker_state::LiveSpawnRouting::none().with_metadata(
            boss_protocol::LiveWorkerMetadata {
                conversation_feed: true,
                ..Default::default()
            },
        ),
    );
    let marked = || {
        state
            .live_worker_states_snapshot()
            .iter()
            .filter(|live| live.conversation_feed)
            .count()
    };
    assert_eq!(marked(), 1);

    // With the feed off every pane keeps its terminal.
    state
        .feature_flags
        .set(boss_feature_flags::WORKER_CONVERSATION_FEED_FLAG, false)
        .unwrap();
    assert_eq!(marked(), 0);
}
