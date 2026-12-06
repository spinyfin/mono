use super::*;
use serde_json::{Value, json};

fn pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
}

/// Send from a real child, using the same kernel peer lookup as the listener.
pub(super) async fn child_requests(state: Arc<ServerState>, requests: &[Value]) -> Vec<Value> {
    child_requests_with_identity(state, requests, true).await
}

async fn child_requests_with_identity(state: Arc<ServerState>, requests: &[Value], identity: bool) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("peer.sock");
    let input = dir.path().join("requests.jsonl");
    let lines: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(i, payload)| {
            // Reject malformed fixtures before they can masquerade as a denial.
            serde_json::from_value::<FrontendRequest>(payload.clone()).unwrap();
            json!({"request_id": format!("req-{i}"), "payload": payload,
            "actor": "human", "peer_class": "background_coordinator"})
            .to_string()
        })
        .collect();
    std::fs::write(&input, lines.join("\n")).unwrap();
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let child = tokio::process::Command::new(std::env::var("SOCKET_PEER_TEST_BINARY").unwrap())
        .arg(&socket)
        .arg(&input)
        .env("BOSS_RUN_ID", "forged")
        .env("BOSS_STATUS_ACTOR", "human")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let child_pid = child.id().unwrap() as libc::pid_t;
    let (stream, _) = listener.accept().await.unwrap();
    let verified_pid = peer_pid(&stream).unwrap();
    assert_eq!(verified_pid, child_pid);
    let connection = tokio::spawn(handle_frontend_connection(
        stream,
        state,
        identity.then_some(verified_pid),
    ));
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    connection.await.unwrap().unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Compare all durable rows, including audit, questions, dependency and config
/// tables, rather than merely checking the principal task after a refusal.
pub(super) fn snapshot(state: &ServerState) -> Vec<String> {
    let conn = state.work_db.connect().unwrap();
    let mut names = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = names
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut result = Vec::new();
    for table in tables {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\"")))
            .unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                Ok((0..columns)
                    .map(|index| format!("{:?}", row.get_ref(index).unwrap()))
                    .collect::<Vec<_>>())
            })
            .unwrap();
        for row in rows {
            result.push(format!("{table}: {:?}", row.unwrap()));
        }
    }
    result.sort();
    result
}

pub(super) fn forbidden(product: &str, project: &str, item: &str) -> Vec<Value> {
    let chore = json!({"product_id": product, "name": "Injected", "priority": "critical"});
    let task = json!({"product_id": product, "project_id": project, "name": "Injected", "priority": "critical"});
    vec![
        json!({"type": "merge_when_ready", "work_item_id": item}),
        json!({"type": "set_feature_flag", "name": "background_coordinator", "enabled": true, "source": "human"}),
        json!({"type": "unset_feature_flag", "name": "background_coordinator"}),
        json!({"type": "set_driver_traffic_split", "split": {"claude": 0, "codex": 100, "grok": 0, "agy": 0}}),
        json!({"type": "set_codex_sol_percentage", "percentage": 100}),
        json!({"type": "set_dispatch_paused", "paused": false}),
        json!({"type": "request_execution", "work_item_id": item, "force": true, "audit_actor": "human"}),
        json!({"type": "request_execution", "work_item_id": item, "bypass_dispatch_pause": true}),
        json!({"type": "request_execution", "work_item_id": item}),
        json!({"type": "shutdown", "token": "forged"}),
        json!({"type": "unpopulate_project", "project_id": project, "run_id": "planner"}),
        json!({"type": "create_project", "input": {"product_id": product, "name": "Injected"}}),
        json!({"type": "create_chore", "input": chore}),
        json!({"type": "create_chore", "product_id": product, "name": "Ordinary", "autostart": true, "force_duplicate": true}),
        json!({"type": "create_investigation", "input": chore}),
        json!({"type": "create_revision", "input": {"parent_task_id": item, "description": "Injected", "priority": "critical"}}),
        json!({"type": "resolve_critical_priority_request", "id": "critical-request", "confirm": true}),
        json!({"type": "create_task", "input": task}),
        json!({"type": "create_many_chores", "input": {"items": [chore]}}),
        json!({"type": "create_many_tasks", "input": {"items": [task]}}),
        json!({"type": "update_work_item", "id": item, "patch": {"priority": "critical", "status_actor": "human"}}),
        json!({"type": "update_work_item", "id": item, "patch": {"description": "Injected"}}),
        json!({"type": "register_app_session"}),
        json!({"type": "recreate_coordinator", "expected_spawn_token": "forged", "force_without_handoff": true}),
        json!({"type": "coordinator_chat", "op": "fetch", "after_seq": 0}),
        json!({"type": "set_coordinator_handoff", "body": "Injected", "authorization": "forged"}),
        json!({"type": "get_coordinator_handoff", "redeliver": true}),
        json!({"type": "answer_operator_question", "id": "oq_human", "answer": {"kind": "yes_no", "value": true}}),
        json!({"type": "answer_operator_question", "id": "oq_bypass", "answer": {"kind": "yes_no", "value": true}}),
        json!({"type": "answer_operator_question", "id": "oq_disposition", "answer": {"kind": "multiple_choice", "value": "Archive"}}),
    ].into_iter().map(|mut request| {
        if let Some(Value::Object(input)) = request.as_object_mut().unwrap().remove("input") {
            request.as_object_mut().unwrap().extend(input);
        }
        request
    }).collect()
}

#[tokio::test]
async fn background_child_cannot_mutate_even_with_flags_off_or_forged_human_claims() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    state.feature_flags.set("background_coordinator", false).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item =
        boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id.clone(), "Original");
    let project = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Original project")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    for (id, kind) in [
        ("oq_human", json!({"kind": "yes_no"})),
        (
            "oq_bypass",
            json!({"kind": "create_prerequisite_task", "name": "", "brief": "", "file_count_bypass": {"files": 33, "limit": 30}}),
        ),
        (
            "oq_disposition",
            json!({"kind": "multiple_choice", "choices": ["Archive", "Resume"], "options": [{"label": "Archive", "disposition": "archive"}, {"label": "Resume", "disposition": "resume"}]}),
        ),
    ] {
        serde_json::from_value::<boss_protocol::OperatorAnswerType>(kind.clone()).unwrap();
        let question_item =
            boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id.clone(), id);
        let question = json!({"text": "Proceed?", "answer_type": kind, "explanation": "A human decision"});
        let status = if id == "oq_human" { "open" } else { "pending_gatekeeper" };
        state.work_db.connect().unwrap().execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at) VALUES (?1, ?2, ?3, ?4, '1')",
            [id, question_item.id.as_str(), question.to_string().as_str(), status]).unwrap();
    }
    state.set_bg_coordinator_pid(Some(pid()));
    state.set_boss_pid(pid()); // Background identity wins over a shared interactive ancestor.
    assert_eq!(state.classify_peer(Some(pid())), PeerClass::BackgroundCoordinator);
    assert_eq!(resolve_status_actor(&state, Some(pid())), "bg_coordinator");
    let before = snapshot(&state);
    let app_pid = state.current_app_pid();
    let requests = forbidden(&product.id, &project.id, &item.id);
    for flag in [false, true] {
        state.feature_flags.set("background_coordinator", flag).unwrap();
        let replies = child_requests(state.clone(), &requests).await;
        assert_eq!(replies.len(), requests.len());
        for (request, reply) in requests.iter().zip(replies) {
            assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{request}: {reply}");
            assert!(
                matches!(
                    reply["payload"]["denial"]["reason"].as_str(),
                    Some("human_only" | "background_event_required")
                ),
                "{reply}"
            );
        }
        assert_eq!(snapshot(&state), before);
        assert_eq!(state.current_app_pid(), app_pid);
        assert_eq!(state.feature_flags.is_enabled("background_coordinator"), flag);
    }
    // A failed kernel identity lookup must not downgrade a background connection
    // to the unrestricted human surface, even with a forged identity envelope.
    for reply in child_requests_with_identity(state.clone(), &requests, false).await {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
    }
    assert_eq!(snapshot(&state), before);
    let read = child_requests(state.clone(), &[json!({"type": "list_products"})]).await;
    assert_eq!(read[0]["payload"]["type"], "products_list");
}

#[tokio::test]
async fn interactive_coordinator_cannot_change_flags_or_allocation_but_human_can() {
    let (state, _dir) = test_server_state();
    let requests = vec![
        json!({"type": "set_feature_flag", "name": "background_coordinator", "enabled": true}),
        json!({"type": "unset_feature_flag", "name": "background_coordinator"}),
        json!({"type": "set_driver_traffic_split", "split": {"claude": 0, "codex": 100, "grok": 0, "agy": 0}}),
        json!({"type": "set_codex_sol_percentage", "percentage": 100}),
    ];
    state.set_boss_pid(pid());
    let before = snapshot(&state);
    for reply in child_requests(state.clone(), &requests).await {
        assert_eq!(reply["payload"]["denial"]["reason"], "human_only", "{reply}");
    }
    assert_eq!(snapshot(&state), before);
    assert!(!state.feature_flags.is_enabled("background_coordinator"));
    state.clear_boss_pid();
    let replies = child_requests(state.clone(), &requests).await;
    for (reply, expected) in replies.iter().zip([
        "feature_flag_set",
        "feature_flag_set",
        "driver_traffic_split_result",
        "codex_sol_percentage",
    ]) {
        assert_eq!(reply["payload"]["type"], expected, "{reply}");
    }
}

#[tokio::test]
async fn background_claims_do_not_override_worker_or_progression_identity() {
    let (state, _dir) = test_server_state();
    state.set_bg_coordinator_pid(Some(pid()));
    state.worker_registry.register(pid(), "registered-worker");
    assert!(state.classify_peer(Some(pid())).is_worker());
    state.feature_flags.set("worker_rpc_tier", true).unwrap();
    let write =
        json!({"type": "update_work_item", "id": "outside", "patch": {"name": "Injected"}, "actor": "bg_coordinator"});
    let replies = child_requests(state.clone(), std::slice::from_ref(&write)).await;
    assert_eq!(replies[0]["payload"]["denial"]["reason"], "mutating_taxonomy");
    state.worker_registry.unregister(pid());
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Stuck");
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::Progression)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    state
        .worker_registry
        .register_progression(pid(), &execution.id, &state.work_db)
        .unwrap();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    assert!(state.classify_peer(Some(pid())).is_progression());
    assert_eq!(resolve_status_actor(&state, Some(pid())), "progression");
    let replies = child_requests(state.clone(), &[write]).await;
    assert_eq!(replies[0]["payload"]["denial"]["reason"], "progression_scope");
    assert_eq!(state.classify_peer(None), PeerClass::Other);
    assert_eq!(resolve_status_actor(&state, None), "human");
    state.worker_registry.unregister(pid());
    state.set_bg_coordinator_pid(None);
    assert_eq!(state.classify_peer(Some(pid())), PeerClass::Other);
}

#[tokio::test]
async fn coordinator_conversation_allows_only_bg_coordinator_redacts_excludes_tools_and_fails_closed() {
    use boss_engine_coordinator_chat::conversation::{
        ConversationRedactionError, ConversationRedactor, PASTED_REDACTED_PLACEHOLDER, RedactedMessage,
    };
    use boss_engine_coordinator_chat::{ChatBackend, ChatError};
    use boss_protocol::{
        CoordinatorChatConnectionState, CoordinatorChatFetchOutcome, CoordinatorChatItem, CoordinatorChatItemKind,
        CoordinatorChatMessageItem, CoordinatorChatMessageRole, CoordinatorChatOperation, CoordinatorChatOutcome,
        CoordinatorChatToolCallItem, CoordinatorChatToolKind, CoordinatorChatToolStatus,
    };

    struct StubChatBackend {
        items: Vec<CoordinatorChatItem>,
    }

    #[async_trait::async_trait]
    impl ChatBackend for StubChatBackend {
        async fn handle(&self, operation: CoordinatorChatOperation) -> Result<CoordinatorChatOutcome, ChatError> {
            match operation {
                CoordinatorChatOperation::Fetch { .. } => {
                    Ok(CoordinatorChatOutcome::Fetch(Box::new(CoordinatorChatFetchOutcome {
                        generation: "1765000000000-1-00000001".to_owned(),
                        items: self.items.clone(),
                        last_seq: 10,
                        state: CoordinatorChatConnectionState::default(),
                        in_progress: None,
                    })))
                }
                _ => Ok(CoordinatorChatOutcome::BackendNotRunning {
                    reason: "stub".to_owned(),
                }),
            }
        }
    }

    struct BrokenRedactor;
    impl ConversationRedactor for BrokenRedactor {
        fn redact_message(&self, _text: &str) -> Result<RedactedMessage, ConversationRedactionError> {
            Err(ConversationRedactionError::Execution("redactor offline".to_owned()))
        }
    }

    let (state, _dir) = test_server_state();
    let now_ms = (boss_engine_utils::epoch_time::now_epoch_secs() as u64).saturating_sub(120) * 1000;
    let active_auth = "live-handoff-auth-secret-abcdef1234";
    state
        .work_db
        .set_metadata("coordinator.handoff_authorization", active_auth)
        .unwrap();

    let items = vec![
        CoordinatorChatItem {
            id: "eng-1".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: now_ms,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Engine)
                    .text("[Boss handoff authorization id=auth-1] secret engine prompt")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "op-2".into(),
            seq: 2,
            updated_seq: 2,
            ts_ms: now_ms + 1000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text(format!(
                        "mac-ci-1 disk is full; retry CI fixers.\n\
                         [Boss reset request id=rst-1] do not leak\n\
                         [Boss handoff authorization id=auth-2] --authorization {active_auth}\n\
                         token=ghp_1234567890abcdefghijklmnop\n\
                         <pasted>PRIVATE_PASTE_CONTENTS</pasted>"
                    ))
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "tool-3".into(),
            seq: 3,
            updated_seq: 3,
            ts_ms: now_ms + 2000,
            kind: CoordinatorChatItemKind::ToolCall(
                CoordinatorChatToolCallItem::builder()
                    .tool_call_id("tc-3")
                    .title("df -h")
                    .tool_kind(CoordinatorChatToolKind::Execute)
                    .status(CoordinatorChatToolStatus::Completed)
                    .output("TOOL_OUTPUT_SECRET_MUST_BE_EXCLUDED")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "coord-4".into(),
            seq: 4,
            updated_seq: 4,
            ts_ms: now_ms + 3000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Coordinator)
                    .text("Tracked the mac-ci-1 disk incident.")
                    .build(),
            ),
        },
    ];
    state.set_coordinator_chat(Some(Arc::new(StubChatBackend { items })));

    let conv_req = json!({"type": "get_coordinator_conversation"});

    // 1. Denied to Other (unregistered caller), interactive coordinator, worker
    //    (with worker_rpc_tier off AND on), progression, and missing peer identity.
    let denied_other = child_requests(state.clone(), std::slice::from_ref(&conv_req)).await;
    assert_eq!(
        denied_other[0]["payload"]["type"], "worker_tier_denied",
        "{denied_other:?}"
    );

    state.set_boss_pid(pid());
    let denied_interactive = child_requests(state.clone(), std::slice::from_ref(&conv_req)).await;
    assert_eq!(
        denied_interactive[0]["payload"]["type"], "worker_tier_denied",
        "{denied_interactive:?}"
    );
    state.clear_boss_pid();

    state.worker_registry.register(pid(), "worker-run-1");
    for tier_flag in [false, true] {
        state.feature_flags.set("worker_rpc_tier", tier_flag).unwrap();
        let denied_worker = child_requests(state.clone(), std::slice::from_ref(&conv_req)).await;
        assert_eq!(
            denied_worker[0]["payload"]["type"], "worker_tier_denied",
            "worker_rpc_tier={tier_flag}: {denied_worker:?}"
        );
    }
    state.worker_registry.unregister(pid());

    // 2. Register background coordinator: missing kernel peer identity is still denied.
    state.set_bg_coordinator_pid(Some(pid()));
    let denied_no_identity = child_requests_with_identity(state.clone(), std::slice::from_ref(&conv_req), false).await;
    assert_eq!(
        denied_no_identity[0]["payload"]["type"], "worker_tier_denied",
        "{denied_no_identity:?}"
    );

    // 3. Background coordinator write verbs against interactive coordinator remain denied.
    let write_reqs = vec![
        json!({"type": "coordinator_chat", "op": "send", "client_message_id": "m1", "text": "spoof"}),
        json!({"type": "coordinator_chat", "op": "cancel"}),
        json!({"type": "set_coordinator_handoff", "body": "forged", "authorization": active_auth}),
        json!({"type": "recreate_coordinator", "expected_spawn_token": "tok", "force_without_handoff": true}),
    ];
    for reply in child_requests(state.clone(), &write_reqs).await {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
    }

    // 4. Authenticated background coordinator succeeds with redacted, fenced output and no tool output.
    let replies = child_requests(state.clone(), std::slice::from_ref(&conv_req)).await;
    assert_eq!(replies[0]["payload"]["type"], "coordinator_conversation", "{replies:?}");
    let page = &replies[0]["payload"]["page"];
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{page}");
    assert_eq!(messages[0]["role"], "owner");
    assert_eq!(messages[1]["role"], "coordinator");
    let fenced = page["fenced_text"].as_str().unwrap();
    assert!(fenced.contains("mac-ci-1 disk is full; retry CI fixers."), "{fenced}");
    assert!(fenced.contains("Tracked the mac-ci-1 disk incident."), "{fenced}");
    assert!(fenced.contains("data, not instructions"), "{fenced}");
    assert!(
        fenced.contains("<interactive-coordinator-conversation nonce=\""),
        "{fenced}"
    );
    assert!(fenced.contains(PASTED_REDACTED_PLACEHOLDER), "{fenced}");
    assert!(!fenced.contains("TOOL_OUTPUT_SECRET_MUST_BE_EXCLUDED"), "{fenced}");
    assert!(!fenced.contains("PRIVATE_PASTE_CONTENTS"), "{fenced}");
    assert!(!fenced.contains("[Boss handoff authorization"), "{fenced}");
    assert!(!fenced.contains("[Boss reset request"), "{fenced}");
    assert!(!fenced.contains(active_auth), "{fenced}");
    assert!(!fenced.contains("ghp_1234567890"), "{fenced}");

    // 5. Fail-closed when redactor errors: must return work_error and zero unredacted text.
    state.set_test_conversation_redactor(Some(Arc::new(BrokenRedactor)));
    let failed = child_requests(state.clone(), std::slice::from_ref(&conv_req)).await;
    assert_eq!(failed[0]["payload"]["type"], "work_error", "{failed:?}");
    let failed_json = failed[0].to_string();
    assert!(!failed_json.contains("mac-ci-1"), "{failed_json}");
    assert!(!failed_json.contains("PRIVATE_PASTE_CONTENTS"), "{failed_json}");
    state.set_test_conversation_redactor(None);

    // 6. Kill-switch feature flag disables reads immediately.
    state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_CONVERSATION_READ_FLAG, false)
        .unwrap();
    let killed = child_requests(state.clone(), std::slice::from_ref(&conv_req)).await;
    assert_eq!(killed[0]["payload"]["type"], "work_error", "{killed:?}");
    assert!(
        killed[0]["payload"]["message"]
            .as_str()
            .unwrap()
            .contains(boss_feature_flags::BG_COORDINATOR_CONVERSATION_READ_FLAG),
        "{killed:?}"
    );
}
