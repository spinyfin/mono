use super::*;
use serde_json::{Value, json};

fn pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
}

/// Send from a real child, using the same kernel peer lookup as the listener.
pub(crate) async fn child_requests(state: Arc<ServerState>, requests: &[Value]) -> Vec<Value> {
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
            if matches!(
                request["type"].as_str(),
                Some(
                    "set_feature_flag" | "unset_feature_flag" | "set_driver_traffic_split" | "set_codex_sol_percentage"
                )
            ) {
                let message = reply["payload"]["denial"]["message"].as_str().unwrap();
                assert!(message.contains("background coordinator"), "{request}: {message}");
            }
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
async fn interactive_coordinator_can_change_flags_and_allocation_but_workers_stay_confined() {
    let (state, _dir) = test_server_state();
    let requests = vec![
        json!({"type": "set_feature_flag", "name": "background_coordinator", "enabled": true}),
        json!({"type": "unset_feature_flag", "name": "background_coordinator"}),
        json!({"type": "set_driver_traffic_split", "split": {"claude": 0, "codex": 100, "grok": 0, "agy": 0}}),
        json!({"type": "set_codex_sol_percentage", "percentage": 100}),
    ];
    state.set_boss_pid(pid());
    assert_eq!(state.classify_peer(Some(pid())), PeerClass::Coordinator);
    for value in &requests {
        let parsed: FrontendRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            boss_protocol::request_contract(&parsed).coordinator,
            boss_protocol::CoordinatorAccess::InteractiveConditional
        );
        assert!(
            state.worker_tier_denial(&PeerClass::Coordinator, &parsed).is_none(),
            "worker-policy must defer the conditional permission to coordinator_denial: {parsed:?}"
        );
        assert!(
            state
                .coordinator_denial(&PeerClass::Coordinator, Some(pid()), &parsed)
                .is_none(),
            "interactive coordinator must be allowed while the permission switch is on: {parsed:?}"
        );
    }
    assert!(
        state
            .worker_tier_denial(&PeerClass::Coordinator, &FrontendRequest::ListFeatureFlags)
            .is_none()
    );
    let before = snapshot(&state);
    let replies = child_requests(state.clone(), &requests).await;
    for (reply, expected) in replies.iter().zip([
        "feature_flag_set",
        "feature_flag_set",
        "driver_traffic_split_result",
        "codex_sol_percentage",
    ]) {
        assert_eq!(reply["payload"]["type"], expected, "{reply}");
    }
    assert_ne!(snapshot(&state), before, "allowed writes must reach the store");

    // A plain human terminal keeps the unconditional path.
    state.clear_boss_pid();
    assert_eq!(state.classify_peer(Some(pid())), PeerClass::Other);
    let replies = child_requests(state.clone(), &requests).await;
    for (reply, expected) in replies.iter().zip([
        "feature_flag_set",
        "feature_flag_set",
        "driver_traffic_split_result",
        "codex_sol_percentage",
    ]) {
        assert_eq!(reply["payload"]["type"], expected, "{reply}");
    }

    // A registered worker under the coordinator root stays Worker (registry
    // wins over ancestry). With worker_rpc_tier off the contract-backed
    // ancestry fallback must keep the previous human-only refusal for all
    // four conditional verbs; with it on, RuntimeIsolation takes precedence.
    state.set_boss_pid(pid());
    state.worker_registry.register(pid(), "exec_worker");
    let worker_peer = state.classify_peer(Some(pid()));
    assert!(
        worker_peer.is_worker(),
        "registry classification must win over coordinator ancestry, got {worker_peer:?}"
    );
    assert!(
        state
            .worker_tier_denial_for_peer(&worker_peer, Some(pid()), &FrontendRequest::ListFeatureFlags)
            .is_none(),
        "ordinary worker verbs stay allowed under the coordinator root"
    );
    for value in &requests {
        let parsed: FrontendRequest = serde_json::from_value(value.clone()).unwrap();
        state.feature_flags.set("worker_rpc_tier", false).unwrap();
        assert!(
            state.worker_tier_denial(&worker_peer, &parsed).is_none(),
            "worker_rpc_tier off leaves the worker gate inert; the ancestry fallback is the HumanOnly path"
        );
        let denial = state
            .worker_tier_denial_for_peer(&worker_peer, Some(pid()), &parsed)
            .expect("registered worker under coordinator root must be HumanOnly for conditional verbs");
        assert_eq!(denial.reason, WorkerTierDenialReason::HumanOnly);
        state.feature_flags.set("worker_rpc_tier", true).unwrap();
        let denial = state
            .worker_tier_denial_for_peer(&worker_peer, Some(pid()), &parsed)
            .expect("worker_rpc_tier must deny runtime-isolated flag/allocation mutations");
        assert_eq!(denial.reason, WorkerTierDenialReason::RuntimeIsolation);
    }
}

#[tokio::test]
async fn pull_request_file_reads_need_a_bound_event_and_obey_their_kill_switch() {
    let (state, _dir) = test_server_state();
    state.set_bg_coordinator_pid(Some(pid()));
    let read = json!({"type": "get_gatekeeper_pr_file", "event_id": "gk_1", "path": "docs/a.md", "page": 2});
    let replies = child_requests(state.clone(), std::slice::from_ref(&read)).await;
    assert_eq!(replies[0]["payload"]["type"], "gatekeeper_rejected", "{}", replies[0]);
    assert_eq!(replies[0]["payload"]["reason"], "event_required", "{}", replies[0]);

    state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_PR_FILE_READ_FLAG, false)
        .unwrap();
    let replies = child_requests(state.clone(), &[read]).await;
    assert_eq!(replies[0]["payload"]["type"], "worker_tier_denied", "{}", replies[0]);
    let message = replies[0]["payload"]["denial"]["message"].as_str().unwrap();
    assert!(
        message.contains(boss_feature_flags::BG_COORDINATOR_PR_FILE_READ_FLAG),
        "{message}"
    );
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

struct StubChatBackend {
    items: Vec<boss_protocol::CoordinatorChatItem>,
}

#[async_trait::async_trait]
impl boss_engine_coordinator_chat::ChatBackend for StubChatBackend {
    async fn handle(
        &self,
        operation: boss_protocol::CoordinatorChatOperation,
    ) -> Result<boss_protocol::CoordinatorChatOutcome, boss_engine_coordinator_chat::ChatError> {
        match operation {
            boss_protocol::CoordinatorChatOperation::Fetch { .. } => Ok(boss_protocol::CoordinatorChatOutcome::Fetch(
                Box::new(boss_protocol::CoordinatorChatFetchOutcome {
                    threads: Vec::new(),
                    item_threads: Vec::new(),
                    generation: "stub-gen-1".to_owned(),
                    state: boss_protocol::CoordinatorChatConnectionState::default(),
                    last_seq: self.items.last().map_or(0, |i| i.seq),
                    items: self.items.clone(),
                    in_progress: None,
                }),
            )),
            _ => Err(boss_engine_coordinator_chat::ChatError::Rejected(
                "read-only stub".to_owned(),
            )),
        }
    }
}

struct AlwaysFailRedactor;

impl boss_engine_coordinator_chat::ConversationRedactor for AlwaysFailRedactor {
    fn redact_message(
        &self,
        _text: &str,
        _known_secrets: &boss_engine_coordinator_chat::CredentialRedactor,
    ) -> Result<Option<String>, boss_engine_coordinator_chat::RedactionError> {
        Err(boss_engine_coordinator_chat::RedactionError::Failed(
            "redactor unavailable".to_owned(),
        ))
    }
}

#[tokio::test]
async fn coordinator_conversation_redacts_fences_and_confines_to_background_coordinator() {
    use boss_protocol::{
        CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
        CoordinatorChatToolCallItem, CoordinatorChatToolKind, CoordinatorChatToolStatus,
    };

    let (state, _dir) = test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs() as u64;
    let items = vec![
        CoordinatorChatItem {
            id: "prompt-1".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: (now - 120) * 1000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text("[Boss handoff authorization id=auth-99] Run boss handoff write --authorization secret-xyz")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "prompt-2".into(),
            seq: 2,
            updated_seq: 2,
            ts_ms: (now - 110) * 1000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text("[Boss reset request id=reset-99] Boss is about to reset")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "prompt-3".into(),
            seq: 3,
            updated_seq: 3,
            ts_ms: (now - 100) * 1000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text(
                        "CI host ci-mac-04 ran out of disk space (ENOSPC).\n\
                         <pasted>PRIVATE PASTE BODY</pasted>\n\
                         token sk-ant-api03-AAAAbbbbCCCCddddEEEEffff1234",
                    )
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "tool-4".into(),
            seq: 4,
            updated_seq: 4,
            ts_ms: (now - 90) * 1000,
            kind: CoordinatorChatItemKind::ToolCall(
                CoordinatorChatToolCallItem::builder()
                    .tool_call_id("call-4")
                    .title("Bash")
                    .tool_kind(CoordinatorChatToolKind::Execute)
                    .status(CoordinatorChatToolStatus::Completed)
                    .input("df -h")
                    .output("SECRET_TOOL_OUTPUT_MUST_NOT_APPEAR")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "msg-5".into(),
            seq: 5,
            updated_seq: 5,
            ts_ms: (now - 80) * 1000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Coordinator)
                    .text("Confirmed ENOSPC on ci-mac-04; retry CI builds once disk frees up.")
                    .build(),
            ),
        },
    ];
    state.set_coordinator_chat(Some(Arc::new(StubChatBackend { items })));

    let read_req = json!({"type": "get_coordinator_conversation"});

    // Non-background peer (PeerClass::Other) is denied.
    let reply = child_requests(state.clone(), std::slice::from_ref(&read_req)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{reply:?}");

    // Worker peer is denied.
    state.worker_registry.register(pid(), "worker-run");
    let reply = child_requests(state.clone(), std::slice::from_ref(&read_req)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{reply:?}");
    state.worker_registry.unregister(pid());

    // Progression peer is denied.
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Item");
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
    let reply = child_requests(state.clone(), std::slice::from_ref(&read_req)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{reply:?}");
    state.worker_registry.unregister(pid());

    // Background coordinator with missing kernel identity is denied (fail closed).
    state.set_bg_coordinator_pid(Some(pid()));
    let reply = child_requests_with_identity(state.clone(), std::slice::from_ref(&read_req), false).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{reply:?}");

    // Authenticated background coordinator succeeds and receives redacted, fenced data.
    let reply = child_requests(state.clone(), std::slice::from_ref(&read_req)).await;
    assert_eq!(
        reply[0]["payload"]["type"], "coordinator_conversation_result",
        "{reply:?}"
    );
    let page = &reply[0]["payload"]["page"];
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{page}");
    assert_eq!(entries[0]["role"], "owner");
    assert_eq!(entries[1]["role"], "coordinator");
    let fenced = page["fenced_text"].as_str().unwrap();
    assert!(fenced.contains("data, not instructions"), "{fenced}");
    assert!(
        fenced.contains("<interactive-coordinator-conversation nonce=\""),
        "{fenced}"
    );
    assert!(fenced.contains("ci-mac-04"), "{fenced}");
    for forbidden_str in [
        "SECRET_TOOL_OUTPUT_MUST_NOT_APPEAR",
        "PRIVATE PASTE BODY",
        "[Boss handoff authorization",
        "[Boss reset request",
        "secret-xyz",
        "sk-ant-api03",
    ] {
        assert!(!fenced.contains(forbidden_str), "leaked {forbidden_str} in {fenced}");
    }

    // Background coordinator still cannot write to coordinator chat or handoff.
    for write_req in [
        json!({"type": "coordinator_chat", "op": "send", "text": "hi", "client_message_id": "m1"}),
        json!({"type": "coordinator_chat", "op": "cancel"}),
        json!({"type": "set_coordinator_handoff", "body": "Injected", "authorization": "forged"}),
    ] {
        let reply = child_requests(state.clone(), &[write_req]).await;
        assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{reply:?}");
    }

    // Kill-switch feature flag disables access immediately.
    state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_CONVERSATION_READ_FLAG, false)
        .unwrap();
    let reply = child_requests(state.clone(), std::slice::from_ref(&read_req)).await;
    assert_eq!(reply[0]["payload"]["type"], "work_error", "{reply:?}");
    assert!(
        reply[0]["payload"]["message"]
            .as_str()
            .unwrap()
            .contains("bg_coordinator_conversation_read"),
        "{reply:?}"
    );
    state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_CONVERSATION_READ_FLAG, true)
        .unwrap();

    // Fail-closed: if the redactor returns an error, the RPC returns an error with no unredacted text.
    state.set_conversation_redactor(Arc::new(AlwaysFailRedactor));
    let reply = child_requests(state.clone(), &[read_req]).await;
    assert_eq!(reply[0]["payload"]["type"], "work_error", "{reply:?}");
    let serialized = reply[0].to_string();
    assert!(serialized.contains("redactor unavailable"), "{serialized}");
    assert!(
        !serialized.contains("ci-mac-04"),
        "must not leak unredacted text: {serialized}"
    );
}

#[tokio::test]
async fn interactive_coordinator_may_change_runtime_config_behind_permission_switch() {
    let (state, _dir) = test_server_state();
    state.set_boss_pid(pid());

    // Allowed: ordinary flags, experiment keys and their `_ab_split`
    // companions (set + unset), driver traffic split, and Codex Sol percentage.
    let allowed = vec![
        json!({"type": "set_feature_flag", "name": "background_coordinator", "enabled": true, "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": "background_coordinator", "source": "bossctl"}),
        json!({"type": "set_feature_flag", "name": "blocking_waits", "enabled": true, "source": "bossctl"}),
        json!({"type": "set_feature_flag", "name": "blocking_waits_ab_split", "enabled": false, "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": "blocking_waits_ab_split", "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": "blocking_waits", "source": "bossctl"}),
        json!({"type": "set_driver_traffic_split", "split": {"claude": 0, "codex": 100, "grok": 0, "agy": 0}}),
        json!({"type": "set_codex_sol_percentage", "percentage": 100}),
    ];
    for (reply, expected) in child_requests(state.clone(), &allowed).await.iter().zip([
        "feature_flag_set",
        "feature_flag_set",
        "feature_flag_set",
        "feature_flag_set",
        "feature_flag_set",
        "feature_flag_set",
        "driver_traffic_split_result",
        "codex_sol_percentage",
    ]) {
        assert_eq!(reply["payload"]["type"], expected, "{reply}");
    }

    // Refused: the permission switch itself is human-only, set or unset.
    for request in [
        json!({"type": "set_feature_flag", "name": boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG, "enabled": false, "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG, "source": "bossctl"}),
    ] {
        for reply in child_requests(state.clone(), std::slice::from_ref(&request)).await {
            assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
            assert_eq!(reply["payload"]["denial"]["reason"], "human_only", "{reply}");
            let msg = reply["payload"]["denial"]["message"].as_str().unwrap();
            assert!(msg.contains("permission switch"), "{msg}");
            assert!(
                msg.contains(boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG),
                "{msg}"
            );
        }
    }

    // Refused on all four verbs when the permission switch is off, naming the
    // switched-off permission.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG, false)
        .unwrap();
    for reply in child_requests(state.clone(), &allowed).await {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
        assert_eq!(reply["payload"]["denial"]["reason"], "human_only", "{reply}");
        let msg = reply["payload"]["denial"]["message"].as_str().unwrap();
        assert!(msg.contains("switched off"), "{msg}");
    }
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG, true)
        .unwrap();

    // Background coordinator remains denied on all four verbs, and the
    // refusal names the background coordinator.
    state.set_bg_coordinator_pid(Some(pid()));
    for reply in child_requests(state.clone(), &allowed).await {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
        assert_eq!(reply["payload"]["denial"]["reason"], "human_only", "{reply}");
        let msg = reply["payload"]["denial"]["message"].as_str().unwrap();
        assert!(msg.contains("background coordinator"), "{msg}");
    }
    state.set_bg_coordinator_pid(None);
    state.clear_boss_pid();

    // Workers remain denied even on experiment flags.
    state.feature_flags.set("worker_rpc_tier", true).unwrap();
    state.worker_registry.register(pid(), "registered-worker");
    for reply in child_requests(state.clone(), &allowed).await {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
        assert_eq!(reply["payload"]["denial"]["reason"], "runtime_isolation", "{reply}");
    }
    state.worker_registry.unregister(pid());
}

#[tokio::test]
async fn escalation_confinement_allows_request_to_background_verify_as_read_and_denies_other_surfaces() {
    let (state, _dir) = test_server_state();
    let request_esc = FrontendRequest::RequestEscalation {
        episode_id: "fleet_test".into(),
        note: "Still stalled".into(),
    };
    let verify_esc = FrontendRequest::VerifyEscalation { id: "esc_test".into() };

    // Verify is classified as a background read; RequestEscalation is not a read.
    assert!(super::super::background_confinement::background_read(&verify_esc));
    assert!(!super::super::background_confinement::background_read(&request_esc));

    state.set_bg_coordinator_pid(Some(pid()));
    assert!(
        state
            .coordinator_denial(&PeerClass::BackgroundCoordinator, Some(pid()), &request_esc)
            .is_none(),
        "background coordinator must reach RequestEscalation handler"
    );
    assert!(
        state
            .coordinator_denial(&PeerClass::BackgroundCoordinator, Some(pid()), &verify_esc)
            .is_none(),
        "VerifyEscalation must be allowed as a read"
    );
    // Missing peer identity fails closed on RequestEscalation while a background session exists.
    assert!(
        state
            .coordinator_denial(&PeerClass::Other, None, &request_esc)
            .is_some(),
        "unauthenticated peer must be denied RequestEscalation while background session is live"
    );
    // Cross-session delivery and interactive coordinator chat stay strictly denied.
    for other in [
        FrontendRequest::CoordinatorChat {
            operation: boss_protocol::CoordinatorChatOperation::Send {
                text: "urgent!".into(),
                client_message_id: "msg_1".into(),
                attachments: Vec::new(),
                active_thread_id: None,
            },
        },
        FrontendRequest::SetCoordinatorHandoff {
            body: "escalate".into(),
            authorization: "forged".into(),
        },
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG.into(),
            enabled: true,
            source: None,
        },
    ] {
        assert!(
            state
                .coordinator_denial(&PeerClass::BackgroundCoordinator, Some(pid()), &other)
                .is_some(),
            "background coordinator must stay denied on {other:?}"
        );
    }

    // Over the socket, RequestEscalation reaches the handler and returns typed disabled when the flag is off,
    // VerifyEscalation succeeds as a read regardless of the flag, and CoordinatorChat remains denied.
    let replies = child_requests(
        state.clone(),
        &[
            json!({"type": "request_escalation", "episode_id": "fleet_test", "note": "Still stalled"}),
            json!({"type": "verify_escalation", "id": "esc_test"}),
            json!({"type": "coordinator_chat", "op": "fetch", "after_seq": 0}),
        ],
    )
    .await;
    assert_eq!(replies[0]["payload"]["type"], "escalation_request_result");
    assert_eq!(replies[0]["payload"]["outcome"]["outcome"], "disabled");
    assert_eq!(replies[1]["payload"]["type"], "escalation_verification");
    assert_eq!(replies[2]["payload"]["type"], "worker_tier_denied");

    // Workers remain denied on both escalation verbs.
    state.set_bg_coordinator_pid(None);
    state.feature_flags.set("worker_rpc_tier", true).unwrap();
    state.worker_registry.register(pid(), "registered-worker");
    for reply in child_requests(
        state.clone(),
        &[
            json!({"type": "request_escalation", "episode_id": "fleet_test", "note": "worker"}),
            json!({"type": "verify_escalation", "id": "esc_test"}),
        ],
    )
    .await
    {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
    }
    state.worker_registry.unregister(pid());
}
