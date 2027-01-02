use super::*;
pub(super) use boss_engine_test_support::frontend::forbidden;
use boss_work_db::WorkDbTestCreators;
use serde_json::{Value, json};

pub(super) fn snapshot(state: &TestServer) -> Vec<String> {
    boss_engine_test_support::frontend::snapshot(&state.work_db)
}

pub(super) async fn child_requests(state: TestServer, requests: &[Value]) -> Vec<Value> {
    child_requests_with_identity(state, requests, true).await
}

async fn child_requests_with_identity(state: TestServer, requests: &[Value], identity: bool) -> Vec<Value> {
    boss_engine_test_support::frontend::child_requests(requests, identity, move |stream, pid| async move {
        handle_frontend_connection(stream, state, pid).await.unwrap();
    })
    .await
}

fn pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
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
            "interactive coordinator must be allowed: {parsed:?}"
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
async fn pull_request_file_reads_need_a_bound_event() {
    let (state, _dir) = test_server_state();
    state.set_bg_coordinator_pid(Some(pid()));
    let read = json!({"type": "get_gatekeeper_pr_file", "event_id": "gk_1", "path": "docs/a.md", "page": 2});
    let replies = child_requests(state.clone(), std::slice::from_ref(&read)).await;
    assert_eq!(replies[0]["payload"]["type"], "gatekeeper_rejected", "{}", replies[0]);
    assert_eq!(replies[0]["payload"]["reason"], "event_required", "{}", replies[0]);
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
                    message_queue: None,
                    threads: Vec::new(),
                    item_threads: Vec::new(),
                    generation: "stub-gen-1".to_owned(),
                    state: boss_protocol::CoordinatorChatConnectionState::default(),
                    last_seq: self.items.last().map_or(0, |i| i.seq),
                    items: self.items.clone(),
                    in_progress: None,
                    clear: None,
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
async fn interactive_coordinator_may_change_runtime_config() {
    let (state, _dir) = test_server_state();
    state.set_boss_pid(pid());

    // Allowed: ordinary flags, experiment keys and their `_ab_split`
    // companions (set + unset), driver traffic split, and Codex Sol percentage.
    let allowed = vec![
        json!({"type": "set_feature_flag", "name": "background_coordinator", "enabled": true, "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": "background_coordinator", "source": "bossctl"}),
        json!({"type": "set_feature_flag", "name": "ci_as_checkleft", "enabled": true, "source": "bossctl"}),
        json!({"type": "set_feature_flag", "name": "ci_as_checkleft_ab_split", "enabled": false, "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": "ci_as_checkleft_ab_split", "source": "bossctl"}),
        json!({"type": "unset_feature_flag", "name": "ci_as_checkleft", "source": "bossctl"}),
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
async fn client_api_admission_confines_each_caller_by_access_class() {
    use boss_protocol::CoordinatorAccess::{Allow, HumanOnly, InteractiveConditional};
    // (access, is_read)
    const CALLS: [(boss_protocol::CoordinatorAccess, bool); 4] = [
        (Allow, true),
        (Allow, false),
        (HumanOnly, true),
        (InteractiveConditional, false),
    ];
    let (state, _dir) = test_server_state();
    let admitted = || CALLS.map(|(access, is_read)| state.client_api_admission(Some(pid()), "Op", access, is_read));
    let allowed = || admitted().map(|result| result.is_ok());

    assert_eq!(state.classify_peer(Some(pid())), PeerClass::Other);
    assert_eq!(allowed(), [true, true, true, true], "human");

    state.set_boss_pid(pid());
    assert_eq!(state.classify_peer(Some(pid())), PeerClass::Coordinator);
    assert_eq!(allowed(), [true, true, false, true], "interactive coordinator");
    state.set_bg_coordinator_pid(Some(pid()));
    assert_eq!(state.classify_peer(Some(pid())), PeerClass::BackgroundCoordinator);
    assert_eq!(allowed(), [true, false, false, false], "background coordinator");
    // A caller with no kernel identity must not pass as a human.
    let unverified = CALLS.map(|(access, is_read)| state.client_api_admission(None, "Op", access, is_read).is_ok());
    assert_eq!(unverified, [true, false, false, false], "unverified caller");
    state.set_bg_coordinator_pid(None);

    state.worker_registry.register(pid(), "exec-worker");
    for result in admitted() {
        let message = result.unwrap_err();
        assert!(message.contains("not available to worker sessions"), "{message}");
    }
}

#[tokio::test]
async fn typed_reads_withheld_from_the_background_coordinator_are_denied() {
    let (state, _dir) = test_server_state();
    state.set_bg_coordinator_pid(Some(pid()));
    let requests = [
        json!({"type": "capture_status", "run_id": "run_1", "request_id": "req_1"}),
        json!({"type": "download_capture_result_chunk", "run_id": "run_1", "request_id": "req_1", "artifact": "a", "max_bytes": 1}),
        json!({"type": "get_non_blocking_review_findings", "work_item_id": "task_1"}),
        json!({"type": "get_review_drivers"}),
        json!({"type": "get_review_yield_report", "since_epoch_s": 0, "until_epoch_s": 1}),
        json!({"type": "get_run_history"}),
        json!({"type": "query_executions", "query": {}}),
        json!({"type": "verify_coordinator_reset_request", "request_id": "req_1"}),
        json!({"type": "worker_conversation", "run_id": "run_1"}),
    ];
    for (request, reply) in requests.iter().zip(child_requests(state.clone(), &requests).await) {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{request}: {reply}");
        assert_eq!(
            reply["payload"]["denial"]["reason"], "background_event_required",
            "{request}: {reply}"
        );
    }

    // Control: the same caller is admitted to a read that is open to it.
    let open = [json!({"type": "get_engine_version"})];
    let reply = &child_requests(state, &open).await[0];
    assert_ne!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
}

fn critical_request_fixture() -> (TestServer, tempfile::TempDir, String) {
    use rusqlite::params;
    let (state, dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Main broken");
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, coordinator_spawn_token, created_at, started_at)
             VALUES ('gk_test', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', 'spawn-secret', strftime('%s', 'now'), strftime('%s', 'now'))",
            params![
                item.id,
                item.product_id,
                execution.id,
                item.updated_at,
                boss_work_db::gatekeeper::task_description_sha256(&item.description)
            ],
        )
        .unwrap();
    }
    state.set_bg_coordinator_pid(Some(pid()));
    (state, dir, item.id)
}

fn bind_critical_event(state: &TestServer) {
    state.bind_gatekeeper_event(Some(boss_work_db::gatekeeper_guard::GatekeeperBinding {
        event_id: "gk_test".into(),
        spawn_token: "spawn-secret".into(),
    }));
}

#[tokio::test]
async fn background_critical_request_needs_active_event_switch_reason_and_cannot_resolve() {
    let (state, _dir, item_id) = critical_request_fixture();
    bind_critical_event(&state);
    let reason_request = json!({
        "type": "request_critical_priority",
        "ids": [item_id],
        "reason": "main has been failing since 09:00"
    });
    let reply = child_requests(state.clone(), std::slice::from_ref(&reason_request)).await;
    assert_eq!(
        reply[0]["payload"]["type"], "critical_priority_requested",
        "{:?}",
        reply[0]
    );
    let priority: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT priority FROM tasks WHERE id = ?1", [&item_id], |row| row.get(0))
        .unwrap();
    assert_eq!(priority, "medium", "requesting critical must not change priority");
    let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
    let action = actions
        .iter()
        .find(|action| action.action_kind == boss_protocol::GatekeeperActionKind::RequestCriticalPriority)
        .expect("background critical request must record a gatekeeper action");
    let detail: serde_json::Value = serde_json::from_str(&action.detail_json).unwrap();
    assert_eq!(detail["item_ids"], json!([item_id]));
    assert_eq!(detail["reason"], "main has been failing since 09:00");
    assert_eq!(action.target_id, item_id);

    // No bound evaluating event: denied before creating anything.
    state.bind_gatekeeper_event(None);
    let reply = child_requests(state.clone(), std::slice::from_ref(&reason_request)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{:?}", reply[0]);

    // Kill switch off: the reason form is refused.
    bind_critical_event(&state);
    state
        .feature_flags
        .set("coordinator_critical_suggestions", false)
        .unwrap();
    let reply = child_requests(state.clone(), std::slice::from_ref(&reason_request)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{:?}", reply[0]);
    state
        .feature_flags
        .set("coordinator_critical_suggestions", true)
        .unwrap();

    // A background request carrying `ask` is refused.
    let ask_request = json!({
        "type": "request_critical_priority",
        "ids": [item_id],
        "ask": "please set it critical",
        "reason": "main has been failing since 09:00"
    });
    let reply = child_requests(state.clone(), std::slice::from_ref(&ask_request)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{:?}", reply[0]);

    // The background coordinator cannot resolve a critical request.
    let resolve = json!({
        "type": "resolve_critical_priority_request",
        "id": "critical_request_forged",
        "confirm": true
    });
    let reply = child_requests(state.clone(), std::slice::from_ref(&resolve)).await;
    assert_eq!(reply[0]["payload"]["type"], "worker_tier_denied", "{:?}", reply[0]);
}
