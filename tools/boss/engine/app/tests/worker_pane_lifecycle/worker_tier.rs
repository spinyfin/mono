// Worker RPC tier: peer classification, the pre-dispatch verb gate, and the
// outbound row sanitizer.
//
// The verb *table* is the `boss-engine-worker-policy` crate's business and is
// tested there. What is unique to this layer — and therefore what is tested
// here — is the wiring: that a worker-descended socket peer is recognised as
// one and resolved to its run, that the flag really does gate enforcement,
// that a coordinator shell is untouched, and that the gate and the sanitizer
// are actually installed in the connection path rather than merely written.
//
// The last point is why several tests below drive a real `UnixStream` pair
// through `handle_frontend_connection` instead of calling the pure functions:
// a unit test of `sanitize_event_for_worker` passes whether or not anything
// calls it.
//
// Classification is exercised with the test process's own pid registered as a
// worker — `lookup_with_ancestor_walk` treats a pid as its own ancestor, so
// registering `std::process::id()` makes this process look exactly like a
// worker session, the same trick `t03`, `trust_authorization` and `proposals`
// use.

use super::*;
use boss_protocol::WorkerTierDenialReason;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn critical_confirmation_authenticates_socket_peer_even_with_worker_gate_disabled() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let chore =
        boss_engine_runtime::test_support::create_test_chore(&state.work_db, product.id, "Priority confirmation");
    let request = serde_json::json!({"request_id": "request-critical", "payload": {
        "type": "request_critical_priority", "ids": [chore.id], "ask": "Please make this critical."
    }})
    .to_string();
    let refused = round_trip(state.clone(), Some(self_pid()), &request).await;
    assert_eq!(refused["payload"]["type"], "work_error");
    state.set_boss_pid(self_pid());
    state.set_app_pid(i32::MAX);
    let register =
        serde_json::json!({"request_id": "forge-app", "payload": {"type": "register_app_session"}}).to_string();
    let refused = round_trip(state.clone(), Some(self_pid()), &register).await;
    assert_eq!(refused["payload"]["type"], "error");
    assert_eq!(state.current_app_pid(), Some(i32::MAX));
    state.worker_registry.register(self_pid(), "worker");
    let refused = round_trip(state.clone(), Some(self_pid()), &request).await;
    assert_eq!(refused["payload"]["type"], "work_error");
    state.worker_registry.unregister(self_pid());
    let pending = round_trip(state.clone(), Some(self_pid()), &request).await;
    assert_eq!(pending["payload"]["type"], "critical_priority_requested", "{pending}");
    let confirm = serde_json::json!({"request_id": "confirm-critical", "payload": {
        "type": "resolve_critical_priority_request", "id": pending["payload"]["id"], "confirm": true
    }})
    .to_string();
    let refused = round_trip(state.clone(), Some(self_pid()), &confirm).await;
    assert_eq!(refused["payload"]["type"], "work_error");
    state.clear_boss_pid();
    state.worker_registry.register(self_pid(), "worker");
    let refused = round_trip(state.clone(), Some(self_pid()), &register).await;
    assert_eq!(refused["payload"]["type"], "error");
    assert_eq!(state.current_app_pid(), Some(i32::MAX));
    state.worker_registry.unregister(self_pid());
    state.set_app_pid(self_pid());
    state.worker_registry.register(self_pid(), "worker");
    let refused = round_trip(state.clone(), Some(self_pid()), &confirm).await;
    assert_eq!(refused["payload"]["type"], "work_error");
    state.worker_registry.unregister(self_pid());
    let accepted = round_trip(state.clone(), Some(self_pid()), &confirm).await;
    assert_eq!(accepted["payload"]["type"], "critical_priority_resolved", "{accepted}");
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&chore.id).unwrap() else {
        panic!("chore")
    };
    assert_eq!(updated.priority, "critical");
    let replay = round_trip(state.clone(), Some(self_pid()), &confirm).await;
    assert_eq!(replay["payload"]["type"], "work_error");
}

fn self_pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
}

/// A `ServerState` with this process registered as the worker running
/// `run_id`, and `worker_rpc_tier` enabled.
fn enforcing_state(run_id: &str) -> (Arc<ServerState>, tempfile::TempDir) {
    let (server_state, dir) = test_server_state();
    server_state.worker_registry.register(self_pid(), run_id.to_owned());
    server_state
        .feature_flags
        .set("worker_rpc_tier", true)
        .expect("worker_rpc_tier must be a registered flag");
    (server_state, dir)
}

/// A representative denied verb: the exact call the design names as the gap
/// this task closes ("The only things stopping a worker from `boss task
/// update` today are prompt text").
fn denied_request() -> FrontendRequest {
    FrontendRequest::UpdateWorkItem {
        id: "task_1".to_owned(),
        patch: Box::new(boss_protocol::WorkItemPatch::default()),
    }
}

/// A representative allowed verb.
fn allowed_request() -> FrontendRequest {
    FrontendRequest::ListProducts
}

#[tokio::test]
async fn specialized_effort_requests_stay_on_the_originating_item() {
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, FrontendEvent};
    for kind in [
        ExecutionKind::AnswerAgent,
        ExecutionKind::PrReviewGuide,
        ExecutionKind::Progression,
    ] {
        let (state, _dir) = test_server_state();
        state.feature_flags.set("worker_rpc_tier", true).unwrap();
        // Attention-only mode: every kind below, progression included, then
        // reports through the same open item. Auto-apply has its own tests.
        state.feature_flags.set("auto_apply_effort_escalation", false).unwrap();
        let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
        let (item_id, execution, product_id) = match kind {
            ExecutionKind::Progression => {
                let chore = boss_engine_runtime::test_support::create_test_chore_manual(
                    &state.work_db,
                    &product.id,
                    "Needs broader analysis",
                );
                let execution = state
                    .work_db
                    .create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(&chore.id)
                            .repo_remote_url("https://github.com/example/repo")
                            .kind(kind.clone())
                            .status(ExecutionStatus::Ready)
                            .build(),
                    )
                    .unwrap();
                (chore.id, execution, product.id.clone())
            }
            ExecutionKind::AnswerAgent => {
                let (root, series) = boss_work_db::test_support::seed_published_guide(&state.work_db, 11);
                let comment = boss_work_db::test_support::add_guide_comment(&state.work_db, &series, "why?");
                let execution = state
                    .work_db
                    .create_answer_agent_execution(&comment.id, "https://github.com/example/repo")
                    .unwrap();
                let product_id = state.work_db.get_work_item(&root).unwrap().product_id().to_owned();
                (comment.id, execution, product_id)
            }
            ExecutionKind::PrReviewGuide => {
                let root = boss_engine_runtime::test_support::create_test_chore_manual(
                    &state.work_db,
                    &product.id,
                    "Needs a guide",
                );
                let (_, comparison) = boss_work_db::test_support::seed_review_guide_series(&state.work_db, &root.id);
                let execution = state
                    .work_db
                    .create_pr_review_guide_execution(&comparison, "https://github.com/example/repo")
                    .unwrap();
                (comparison, execution, product.id.clone())
            }
            _ => unreachable!(),
        };
        let push_session = format!("push-{kind:?}");
        let push_sink = make_session_sink();
        state
            .topic_broker
            .register_session(&push_session, push_sink.clone())
            .await;
        state
            .topic_broker
            .subscribe(&push_session, &[boss_protocol::work_product_topic(&product_id)])
            .await;
        if kind == ExecutionKind::Progression {
            state
                .worker_registry
                .register_progression(self_pid(), &execution.id, &state.work_db)
                .unwrap();
        } else {
            state.worker_registry.register(self_pid(), &execution.id);
        }
        let request = |run_id: &str| {
            serde_json::json!({"request_id":"effort", "payload": {
                "type":"submit_proposal", "run_id":run_id, "kind":"effort_escalation",
                "payload":{"requested_level":"large", "reason":"requires broader analysis"}
            }})
            .to_string()
        };
        let refused = round_trip(state.clone(), Some(self_pid()), &request("another-run")).await;
        assert_eq!(refused["payload"]["type"], "proposal_rejected", "{kind:?}: {refused}");
        assert_eq!(refused["payload"]["error"]["code"], "attribution_mismatch");
        let accepted = round_trip(state.clone(), Some(self_pid()), &request(&execution.id)).await;
        assert_eq!(
            accepted["payload"]["type"], "proposal_submitted",
            "{kind:?}: {accepted}"
        );
        assert_eq!(accepted["payload"]["proposal"]["work_item_id"], item_id);
        let items = state.work_db.list_attention_items(&execution.id).unwrap();
        assert!(
            items
                .iter()
                .any(|item| item.kind == "worker_escalation" && item.status == "open")
        );
        assert_eq!(
            state.work_db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Ready
        );
        let applied_ref = accepted["payload"]["proposal"]["applied_ref"]
            .as_str()
            .expect("applied attention id")
            .to_owned();
        push_sink.close();
        let mut found = false;
        while let Some(pushed) = push_sink.next().await {
            if let FrontendEvent::AttentionItemCreated { item } = pushed.payload {
                assert_eq!(item.id, applied_ref, "{kind:?}");
                found = true;
                break;
            }
        }
        assert!(found, "{kind:?}: AttentionItemCreated must be published");
    }
}

#[tokio::test]
async fn progression_gate_is_unconditional_and_precedes_proposal_dispatch() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Stuck");
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::TaskImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    // Register an ancestor, exercising the same walk used for ordinary workers.
    let parent = boss_engine_runtime::worker_registry::parent_pid(self_pid())
        .unwrap()
        .unwrap();
    state
        .worker_registry
        .register_progression(parent, &execution.id, &state.work_db)
        .unwrap();
    let peer = state.classify_peer(Some(self_pid()));
    assert_eq!(
        peer,
        PeerClass::Progression {
            run_id: execution.id.clone()
        }
    );
    assert!(state.authorize_rpc(RpcTier::Progression, Some(self_pid())));
    assert!(!state.authorize_rpc(RpcTier::Worker, Some(self_pid())));
    // Progression peers are agents: the critical-raise guard covers them and
    // their writes are attributed to the progression actor, not `human`.
    assert!(peer.is_agent());
    assert!(!peer.is_worker());
    assert_eq!(
        resolve_status_actor(&state, Some(self_pid())),
        boss_protocol::LAST_STATUS_ACTOR_PROGRESSION
    );
    assert!(work_items::resolve_write_actor(&state, Some(self_pid()), Some("critical"), Some("medium")).is_err());
    assert_eq!(
        work_items::resolve_write_actor(&state, Some(self_pid()), Some("high"), Some("medium")).unwrap(),
        boss_protocol::LAST_STATUS_ACTOR_PROGRESSION
    );
    let denial = state.progression_scope_denial(&peer, "test", "outside").unwrap();
    assert_eq!(denial.reason, WorkerTierDenialReason::ProgressionScope);
    assert!(!denial.message.contains("boss propose blocked"), "{}", denial.message);
    assert!(state.progression_scope_denial(&peer, "test", &item.id).is_none());
    assert!(state.progression_scope_denial(&peer, "test", "outside").is_some());
    assert!(
        state
            .progression_scope_denial(&PeerClass::Other, "test", &item.id)
            .is_some()
    );
    // The kinds enabled for progression (`done`, `followup-task`, the verbs) reach
    // the proposal handler, which judges the empty payload; every other kind is
    // refused at the gate, before any handler runs.
    for &kind in boss_protocol::ProposalKind::ALL {
        let request = serde_json::json!({"request_id": "proposal", "payload": {
            "type": "submit_proposal", "run_id": execution.id, "kind": kind,
            "payload": {}
        }})
        .to_string();
        let response = round_trip(state.clone(), Some(self_pid()), &request).await;
        if boss_engine_worker_policy::proposal_kind_decision(RpcTier::Progression, kind).is_allowed() {
            // Judged by the handler: an empty payload is invalid for most, and the
            // all-optional verbs are refused because this fixture run is not a
            // progression execution.
            assert_eq!(response["payload"]["type"], "proposal_rejected", "{kind}: {response}");
            let code = response["payload"]["error"]["code"].as_str().unwrap().to_owned();
            assert!(
                ["validation_failed", "not_accepted"].contains(&code.as_str()),
                "{kind}: {code}"
            );
        } else {
            assert_eq!(response["payload"]["type"], "worker_tier_denied", "{kind}");
            assert_eq!(response["payload"]["denial"]["verb"], format!("SubmitProposal:{kind}"));
        }
    }
    let request =
        r#"{"request_id":"write","payload":{"type":"update_work_item","id":"outside","patch":{"name":"No"}}}"#;
    let response = round_trip(state.clone(), Some(self_pid()), request).await;
    assert_eq!(response["payload"]["type"], "worker_tier_denied");
    let request = r#"{"request_id":"read","payload":{"type":"list_products"}}"#;
    let response = round_trip(state.clone(), Some(self_pid()), request).await;
    assert_eq!(response["payload"]["type"], "products_list");
    let run = state
        .work_db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .agent_id("progression_agent")
                .execution_id(&execution.id)
                .transcript_path("/tmp/progression-private.jsonl")
                .build(),
        )
        .unwrap();
    let request = serde_json::json!({"request_id": "runs", "payload": {
        "type": "list_runs", "execution_id": execution.id
    }})
    .to_string();
    let response = round_trip(state.clone(), Some(self_pid()), &request).await;
    assert_eq!(response["payload"]["runs"][0]["id"], run.id);
    assert!(response["payload"]["runs"][0]["transcript_path"].is_null());
    let request = r#"{"request_id":"outside","payload":{"type":"list_runs","execution_id":"exec_other"}}"#;
    let response = round_trip(state.clone(), Some(self_pid()), request).await;
    assert_eq!(response["payload"]["type"], "worker_tier_denied");
    state.worker_registry.unregister(parent);
    assert_eq!(state.classify_peer(Some(self_pid())), PeerClass::Other);
}

/// A registered progression pane submits verbs through the real connection path:
/// the engine applies an in-scope verb, refuses one aimed outside the
/// neighbourhood the run was spawned with, and a worker session is shut out of
/// the verbs by the tier (and by the handler when the tier is not enforced).
#[tokio::test]
async fn progression_verbs_apply_in_scope_and_are_refused_outside_it_and_to_workers() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item =
        boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id.clone(), "Stale block");
    let outside = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Elsewhere");
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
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
        .work_db
        .record_progression_episode(&execution.id, "fingerprint-1", "S4_dependency")
        .unwrap();
    let parent = boss_engine_runtime::worker_registry::parent_pid(self_pid())
        .unwrap()
        .unwrap();
    state
        .worker_registry
        .register_progression(parent, &execution.id, &state.work_db)
        .unwrap();
    let submit = |kind: &str, payload: serde_json::Value| {
        serde_json::json!({"request_id": "verb", "payload": {
            "type": "submit_proposal", "run_id": execution.id, "kind": kind, "payload": payload
        }})
        .to_string()
    };

    // Outside the neighbourhood: refused by the handler, nothing written.
    let response = round_trip(
        state.clone(),
        Some(self_pid()),
        &submit("depend", serde_json::json!({"on": outside.id})),
    )
    .await;
    assert_eq!(response["payload"]["type"], "proposal_rejected", "{response}");
    assert_eq!(response["payload"]["error"]["code"], "not_accepted");
    assert!(
        response["payload"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside the neighbourhood")
    );

    // In scope: applied, stamped as the progression actor.
    let response = round_trip(
        state.clone(),
        Some(self_pid()),
        &submit("unblock", serde_json::json!({})),
    )
    .await;
    assert_eq!(response["payload"]["type"], "proposal_submitted", "{response}");
    assert_eq!(response["payload"]["proposal"]["state"], "applied");
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&item.id).unwrap() else {
        panic!("chore")
    };
    assert_eq!(updated.status, boss_protocol::TaskStatus::Todo);
    let actor: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT last_status_actor FROM tasks WHERE id = ?1", [&item.id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(actor, boss_protocol::LAST_STATUS_ACTOR_PROGRESSION);
    state.worker_registry.unregister(parent);

    // A worker session is refused the verbs at the tier when it is enforced.
    let (state, _dir) = enforcing_state("exec_worker");
    let request = serde_json::json!({"request_id": "verb", "payload": {
        "type": "submit_proposal", "run_id": "exec_worker", "kind": "revise", "payload": {"brief": "x"}
    }})
    .to_string();
    let response = round_trip(state, Some(self_pid()), &request).await;
    assert_eq!(response["payload"]["type"], "worker_tier_denied", "{response}");
    assert_eq!(response["payload"]["denial"]["verb"], "SubmitProposal:revise");
}

// ── Classification ───────────────────────────────────────────────────────────

#[test]
fn peer_descending_from_a_registered_worker_resolves_to_its_run() {
    let (server_state, _dir) = test_server_state();
    server_state.worker_registry.register(self_pid(), "exec_abc".to_owned());

    let class = server_state.classify_peer(Some(self_pid()));
    assert!(class.is_worker());
    assert_eq!(
        class.worker_run_id(),
        Some("exec_abc"),
        "classification must resolve the peer to its specific run, not just to 'some worker'",
    );
}

#[test]
fn peer_not_descending_from_a_worker_is_unclassified() {
    let (server_state, _dir) = test_server_state();
    // No worker registered at all: the coordinator's shell, a plain
    // terminal, the app.
    assert!(!server_state.classify_peer(Some(self_pid())).is_worker());
    assert_eq!(server_state.classify_peer(Some(self_pid())).worker_run_id(), None);
}

#[test]
fn connection_without_a_local_peer_pid_is_not_a_worker() {
    // Remote (non-local) peers present no pid. v1 gives them no worker tier;
    // the proposal verbs refuse them explicitly with `no_local_peer`.
    let (server_state, _dir) = test_server_state();
    server_state.worker_registry.register(self_pid(), "exec_abc".to_owned());
    assert!(!server_state.classify_peer(None).is_worker());
}

#[test]
fn worker_tier_authorization_is_not_permissive_without_trust_roots() {
    // `authorize_rpc` short-circuits to `true` for AppOrBoss/BossOnly when
    // neither trust root is registered (test mode / an engine started
    // without the macOS app). `Worker` must NOT inherit that: answering
    // "yes, a worker" there would confine the coordinator to worker tier on
    // exactly the setups where no app is running.
    let (server_state, _dir) = test_server_state();
    assert_eq!(server_state.current_app_pid(), None);
    assert_eq!(server_state.current_boss_pid(), None);
    assert!(server_state.authorize_rpc(RpcTier::AppOrBoss, Some(self_pid())));
    assert!(
        !server_state.authorize_rpc(RpcTier::Worker, Some(self_pid())),
        "RpcTier::Worker must answer from the worker registry, not from the trust-root shortcut",
    );

    server_state.worker_registry.register(self_pid(), "exec_abc".to_owned());
    assert!(server_state.authorize_rpc(RpcTier::Worker, Some(self_pid())));
}

// ── The gate ─────────────────────────────────────────────────────────────────

#[test]
fn denied_verb_from_a_worker_is_refused_with_a_typed_error() {
    let (server_state, _dir) = enforcing_state("exec_abc");
    let class = server_state.classify_peer(Some(self_pid()));

    let denial = server_state
        .worker_tier_denial(&class, &denied_request())
        .expect("a mutating taxonomy verb must be denied at worker tier");
    assert_eq!(denial.verb, "UpdateWorkItem");
    assert_eq!(denial.reason, WorkerTierDenialReason::MutatingTaxonomy);
    assert!(
        denial.use_instead.is_some(),
        "the denial must name the verb to use instead",
    );
}

#[test]
fn allowed_verb_from_a_worker_passes_the_gate() {
    let (server_state, _dir) = enforcing_state("exec_abc");
    let class = server_state.classify_peer(Some(self_pid()));
    assert!(server_state.worker_tier_denial(&class, &allowed_request()).is_none());
}

#[test]
fn coordinator_shell_is_unaffected_by_the_gate() {
    // The acceptance criterion: a human/coordinator shell not descended from
    // a worker pid keeps its existing authority, flag on or off.
    let (server_state, _dir) = test_server_state();
    server_state.feature_flags.set("worker_rpc_tier", true).unwrap();
    // Note: no worker registered, so this pid classifies as Other.
    let class = server_state.classify_peer(Some(self_pid()));
    assert!(!class.is_worker());
    assert!(
        server_state.worker_tier_denial(&class, &denied_request()).is_none(),
        "a shell that is not worker-descended must keep its existing authority",
    );
}

#[test]
fn flag_off_leaves_workers_at_the_historical_user_tier() {
    // Rollback is a flag flip, not a redeploy.
    let (server_state, _dir) = test_server_state();
    server_state.worker_registry.register(self_pid(), "exec_abc".to_owned());
    let class = server_state.classify_peer(Some(self_pid()));
    assert!(class.is_worker(), "classification happens regardless of the flag");
    assert!(
        server_state.worker_tier_denial(&class, &denied_request()).is_none(),
        "with worker_rpc_tier off, a worker must keep the unconditional RpcTier::User behaviour",
    );

    server_state.feature_flags.set("worker_rpc_tier", true).unwrap();
    assert!(
        server_state.worker_tier_denial(&class, &denied_request()).is_some(),
        "flipping the flag on must start enforcing without anything else changing",
    );

    server_state.feature_flags.set("token_experiments", false).unwrap();
    assert!(
        server_state.worker_tier_denial(&class, &denied_request()).is_none(),
        "turning token_experiments off must stop worker_rpc_tier enforcement",
    );
}

// ── End to end over a real connection ────────────────────────────────────────

/// Drive one request through a real `handle_frontend_connection` as `peer_pid`
/// and return the decoded response frame.
async fn round_trip(server_state: Arc<ServerState>, peer_pid: Option<libc::pid_t>, request: &str) -> serde_json::Value {
    let (engine_side, client_side) = tokio::net::UnixStream::pair().unwrap();
    let conn = tokio::spawn(handle_frontend_connection(engine_side, server_state, peer_pid));

    let (read_half, mut write_half) = client_side.into_split();
    let mut reader = BufReader::new(read_half);

    // Drain the Hello push the engine emits on connect.
    let mut hello = String::new();
    reader.read_line(&mut hello).await.unwrap();

    write_half.write_all(request.as_bytes()).await.unwrap();
    write_half.write_all(b"\n").await.unwrap();
    write_half.flush().await.unwrap();

    let mut response = String::new();
    reader.read_line(&mut response).await.unwrap();

    drop(write_half);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), conn).await;

    serde_json::from_str(&response).expect("response must be JSON")
}

#[tokio::test]
async fn registered_worker_under_coordinator_root_keeps_human_only_refusal_with_tier_off() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    state.set_boss_pid(self_pid());
    state.worker_registry.register(self_pid(), "exec_worker");
    assert!(
        state.classify_peer(Some(self_pid())).is_worker(),
        "worker registration must win over coordinator ancestry"
    );

    for name in ["blocking_waits", "blocking_waits_ab_split"] {
        let before = state.feature_flags.is_enabled(name);
        let set = serde_json::json!({"request_id": "worker-exp-set", "payload": {
            "type": "set_feature_flag", "name": name, "enabled": !before, "source": "bossctl"
        }})
        .to_string();
        let reply = round_trip(state.clone(), Some(self_pid()), &set).await;
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{name}: {reply}");
        assert_eq!(reply["payload"]["denial"]["reason"], "human_only", "{name}: {reply}");
        assert_eq!(
            state.feature_flags.is_enabled(name),
            before,
            "a refused worker write must not change the flag"
        );

        let unset = serde_json::json!({"request_id": "worker-exp-unset", "payload": {
            "type": "unset_feature_flag", "name": name, "source": "bossctl"
        }})
        .to_string();
        let reply = round_trip(state.clone(), Some(self_pid()), &unset).await;
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{name}: {reply}");
        assert_eq!(reply["payload"]["denial"]["reason"], "human_only", "{name}: {reply}");
        assert_eq!(
            state.feature_flags.is_enabled(name),
            before,
            "a refused worker unset must not change the flag"
        );
    }
}

#[tokio::test]
async fn denied_verb_never_reaches_its_handler() {
    let (server_state, _dir) = enforcing_state("exec_abc");
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Cleanup");
    let chore_id = chore.id.clone();

    let request = serde_json::json!({
        "request_id": "req-1",
        "payload": {
            "type": "update_work_item",
            "id": chore_id,
            "patch": { "name": "Renamed by a worker" },
        },
    })
    .to_string();

    let parsed = round_trip(server_state.clone(), Some(self_pid()), &request).await;
    assert_eq!(parsed["request_id"], "req-1");
    assert_eq!(parsed["payload"]["type"], "worker_tier_denied");
    assert_eq!(parsed["payload"]["denial"]["verb"], "UpdateWorkItem");
    assert_eq!(
        server_state
            .metrics
            .counter_value("frontend_requests_total.updateworkitem"),
        Some(1)
    );
    assert_eq!(parsed["payload"]["denial"]["reason"], "mutating_taxonomy");
    assert!(
        parsed["payload"]["denial"]["use_instead"]
            .as_str()
            .expect("a mutating-taxonomy denial must carry a redirect")
            .starts_with("boss propose"),
    );

    // The gate runs before dispatch, so the mutation must not have happened.
    let after = server_state.work_db.get_work_item(&chore_id).unwrap();
    let WorkItem::Chore(after) = after else {
        panic!("fixture creates a chore");
    };
    assert_eq!(
        after.name, "Cleanup",
        "a denied verb must be refused before its handler runs, not after",
    );
}

#[tokio::test]
async fn allowed_verb_from_a_worker_still_executes() {
    let (server_state, _dir) = enforcing_state("exec_abc");
    boss_engine_runtime::test_support::create_test_product(&server_state.work_db);

    let request = r#"{"request_id":"req-1","payload":{"type":"list_products"}}"#;
    let parsed = round_trip(server_state, Some(self_pid()), request).await;
    assert_eq!(parsed["payload"]["type"], "products_list");
    assert_eq!(
        parsed["payload"]["products"]
            .as_array()
            .expect("products must be a list")
            .len(),
        1,
    );
}

#[tokio::test]
async fn run_rows_reaching_a_worker_have_their_transcript_path_stripped() {
    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Cleanup");
    let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id);
    let run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .agent_id("agent_1")
                .execution_id(execution.id.clone())
                .transcript_path("/Users/someone/Library/Application Support/Boss/transcripts/exec_abc.jsonl")
                .build(),
        )
        .unwrap();
    assert!(
        run.transcript_path.is_some(),
        "fixture must actually store a transcript path, or this test proves nothing",
    );

    // Register the worker as running *this* execution, not an unrelated one
    // — the point of this test is what a worker sees of its own run, and
    // `run_scope_denies_a_worker_reading_another_executions_runs` below
    // covers the cross-execution case.
    server_state.worker_registry.register(self_pid(), execution.id.clone());
    server_state
        .feature_flags
        .set("worker_rpc_tier", true)
        .expect("worker_rpc_tier must be a registered flag");

    let request = serde_json::json!({
        "request_id": "req-1",
        "payload": { "type": "list_runs", "execution_id": execution.id },
    })
    .to_string();

    // As a worker: the path must be gone.
    let parsed = round_trip(server_state.clone(), Some(self_pid()), &request).await;
    assert_eq!(parsed["payload"]["type"], "runs_list");
    let runs = parsed["payload"]["runs"].as_array().expect("runs must be a list");
    assert_eq!(runs.len(), 1, "the row itself must still be returned, not suppressed");
    assert!(
        runs[0]["transcript_path"].is_null(),
        "a worker must not receive a transcript path, got {:?}",
        runs[0]["transcript_path"],
    );
    // The rest of the row survives — sanitizing must not blank the read.
    assert_eq!(runs[0]["id"], run.id);
    assert_eq!(runs[0]["execution_id"], execution.id);

    let get_request = serde_json::json!({
        "request_id": "get-run",
        "payload": { "type": "get_run", "id": run.id },
    })
    .to_string();
    let single = round_trip(server_state.clone(), Some(self_pid()), &get_request).await;
    assert_eq!(single["request_id"], "get-run");
    assert_eq!(single["payload"]["type"], "run_result");
    assert_eq!(single["payload"]["run"]["id"], run.id);
    assert!(single["payload"]["run"]["transcript_path"].is_null());

    // As a non-worker (no peer pid resolvable to a worker): unchanged. This
    // is what makes the previous assertion meaningful rather than a property
    // of the row never having had a path.
    server_state.worker_registry.unregister(self_pid());
    let parsed = round_trip(server_state.clone(), Some(self_pid()), &request).await;
    let runs = parsed["payload"]["runs"].as_array().unwrap();
    assert_eq!(
        runs[0]["transcript_path"].as_str(),
        run.transcript_path.as_deref(),
        "a coordinator/app connection must keep seeing the transcript path",
    );

    // And with the flag off, a worker connection behaves exactly as it did
    // before this change — the flag is a kill switch for the whole tier, not
    // just for the verb gate.
    server_state.worker_registry.register(self_pid(), execution.id.clone());
    server_state.feature_flags.set("worker_rpc_tier", false).unwrap();
    let parsed = round_trip(server_state, Some(self_pid()), &request).await;
    let runs = parsed["payload"]["runs"].as_array().unwrap();
    assert_eq!(
        runs[0]["transcript_path"].as_str(),
        run.transcript_path.as_deref(),
        "with worker_rpc_tier off, sanitization must be off too",
    );
}

async fn read_worker_frame(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> serde_json::Value {
    let mut line = String::new();
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .expect("outbound frame deadline")
        .unwrap();
    assert_ne!(bytes, 0, "connection closed before the expected frame");
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn subscribed_worker_pushes_use_the_same_sanitizer_and_live_flag_as_responses() {
    let (state, _dir) = enforcing_state("exec_1");
    let (engine_side, client_side) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine_side, state.clone(), Some(self_pid())));
    let (read_half, mut write_half) = client_side.into_split();
    let mut reader = BufReader::new(read_half);
    assert_eq!(read_worker_frame(&mut reader).await["payload"]["type"], "hello");

    let subscribe =
        b"{\"request_id\":\"subscribe\",\"payload\":{\"type\":\"subscribe\",\"topics\":[\"work.product.prod_1\"]}}\n";
    write_half.write_all(subscribe).await.unwrap();
    assert_eq!(
        read_worker_frame(&mut reader).await["payload"]["type"],
        "worker_tier_denied"
    );
    // Subscriptions are deliberately closed to workers under enforcement.
    // Subscribe with the existing kill switch off, then enable it on the same
    // authenticated connection to exercise queued pushes at the writer boundary.
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    write_half.write_all(subscribe).await.unwrap();
    let subscribed = read_worker_frame(&mut reader).await;
    assert_eq!(subscribed["request_id"], "subscribe");
    assert_eq!(subscribed["payload"]["type"], "subscribed");
    assert_eq!(
        subscribed["payload"]["topics"],
        serde_json::json!(["work.product.prod_1"])
    );

    let run = boss_protocol::WorkRun::builder()
        .id("run_1")
        .execution_id("exec_1")
        .agent_id("agent_1")
        .created_at("1700000000")
        .status("active")
        .transcript_path("/private/transcript")
        .artifacts_path("/private/artifacts")
        .build();
    let events = [
        FrontendEvent::RunCreated { run },
        FrontendEvent::WorkTreeUpdate {
            update: boss_protocol::work_tree_delta::WorkTreeUpdate {
                product_id: "prod_1".into(),
                sequence: 1,
                base_sequence: None,
                changes: serde_json::json!({"ideas": [{"body": "private draft"}], "tasks": [{"id": "task_1"}]}),
            },
        },
        FrontendEvent::WorkTreeUpdate {
            update: boss_protocol::work_tree_delta::WorkTreeUpdate {
                product_id: "prod_1".into(),
                sequence: 2,
                base_sequence: Some(1),
                changes: serde_json::json!({"ideas": [{"body": "private draft"}], "tasks": [{"id": "task_1"}]}),
            },
        },
    ];
    for enforced in [true, false] {
        state.feature_flags.set("worker_rpc_tier", enforced).unwrap();
        for event in &events {
            let mut expected = serde_json::to_value(event).unwrap();
            if enforced {
                if let Some(run) = expected.get_mut("run") {
                    run["transcript_path"] = serde_json::Value::Null;
                    run["artifacts_path"] = serde_json::Value::Null;
                } else if expected["update"]["base_sequence"].is_null() {
                    expected["update"]["changes"]["ideas"] = serde_json::json!([]);
                } else {
                    expected["update"]["changes"].as_object_mut().unwrap().remove("ideas");
                }
            }
            state
                .topic_broker
                .publish("work.product.prod_1", FrontendEventEnvelope::push(event.clone()))
                .await;
            let pushed = read_worker_frame(&mut reader).await;
            assert!(pushed["request_id"].is_null());
            assert_eq!(pushed["payload"], expected);
        }
    }
    drop(write_half);
    connection.await.unwrap().unwrap();
}

#[tokio::test]
async fn work_tree_response_filters_private_drafts_only_for_workers() {
    let (state, _dir) = enforcing_state("exec_1");
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let idea = state
        .work_db
        .create_idea(
            boss_protocol::CreateIdeaInput::builder()
                .product_id(&product.id)
                .name("Private draft")
                .body("private body")
                .build(),
        )
        .unwrap();
    let mut responses = Vec::new();
    for worker in [true, false] {
        if !worker {
            state.worker_registry.unregister(self_pid());
        }
        let (engine_side, client_side) = tokio::net::UnixStream::pair().unwrap();
        let connection = tokio::spawn(handle_frontend_connection(engine_side, state.clone(), Some(self_pid())));
        let (read_half, mut write_half) = client_side.into_split();
        let mut reader = BufReader::new(read_half);
        assert_eq!(read_worker_frame(&mut reader).await["payload"]["type"], "hello");
        let request = serde_json::json!({"request_id": "tree", "payload": {
            "type": "get_work_tree", "product_id": product.id,
        }});
        write_half.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        loop {
            let response = read_worker_frame(&mut reader).await;
            if response["request_id"] == "tree" {
                assert_eq!(response["payload"]["type"], "work_tree");
                assert_eq!(response["payload"]["product"]["id"], product.id);
                responses.push(response["payload"].clone());
                break;
            }
        }
        drop(write_half);
        connection.await.unwrap().unwrap();
    }
    assert_eq!(responses[0]["ideas"], serde_json::json!([]));
    assert_eq!(responses[1]["ideas"][0]["id"], idea.id);
    assert_eq!(responses[1]["ideas"][0]["body"], "private body");
    responses[1]["ideas"] = serde_json::json!([]);
    assert_eq!(responses[0], responses[1], "all other board fields survive");
}

/// A worker classified for one execution must not be able to read another
/// execution's run rows via `ListRuns` or `GetRun` — the two verbs are
/// allowed by `worker_verb_decision` (a worker must see its own runs), but
/// [`ServerState::worker_row_scope_denial`] scopes them to the caller's own
/// execution at the connection gate, since the pure verb table has no way to
/// know which execution a `GetRun`/`ListRuns` target belongs to.
#[tokio::test]
async fn run_scope_denies_a_worker_reading_another_executions_runs() {
    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let mine_chore = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Mine");
    let mine_execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, mine_chore.id);
    let other_chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Someone else's");
    let other_execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, other_chore.id);
    let other_run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .agent_id("agent_1")
                .execution_id(other_execution.id.clone())
                .build(),
        )
        .unwrap();

    server_state
        .worker_registry
        .register(self_pid(), mine_execution.id.clone());
    server_state
        .feature_flags
        .set("worker_rpc_tier", true)
        .expect("worker_rpc_tier must be a registered flag");

    // ListRuns against another execution: denied.
    let list_request = serde_json::json!({
        "request_id": "req-1",
        "payload": { "type": "list_runs", "execution_id": other_execution.id },
    })
    .to_string();
    let parsed = round_trip(server_state.clone(), Some(self_pid()), &list_request).await;
    assert_eq!(parsed["payload"]["type"], "worker_tier_denied");
    assert_eq!(parsed["payload"]["denial"]["verb"], "ListRuns");
    assert_eq!(parsed["payload"]["denial"]["reason"], "runtime_isolation");

    // GetRun against another execution's run, by run id: denied.
    let get_request = serde_json::json!({
        "request_id": "req-2",
        "payload": { "type": "get_run", "id": other_run.id },
    })
    .to_string();
    let parsed = round_trip(server_state.clone(), Some(self_pid()), &get_request).await;
    assert_eq!(parsed["payload"]["type"], "worker_tier_denied");
    assert_eq!(parsed["payload"]["denial"]["verb"], "GetRun");
    assert_eq!(parsed["payload"]["denial"]["reason"], "runtime_isolation");

    // ListRuns against its own execution still works.
    let own_request = serde_json::json!({
        "request_id": "req-3",
        "payload": { "type": "list_runs", "execution_id": mine_execution.id },
    })
    .to_string();
    let parsed = round_trip(server_state, Some(self_pid()), &own_request).await;
    assert_eq!(parsed["payload"]["type"], "runs_list");
}

/// A progression session reading another execution's runs is refused with its
/// own tier's guidance, not the worker-only `boss propose blocked` recovery.
#[tokio::test]
async fn run_scope_refusal_for_progression_peers_is_typed_to_their_tier() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let mine_chore = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Mine");
    let mine_execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, mine_chore.id);
    let other_chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Someone else's");
    let other_execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, other_chore.id);
    let other_run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .agent_id("agent_1")
                .execution_id(other_execution.id.clone())
                .build(),
        )
        .unwrap();
    let parent = boss_engine_runtime::worker_registry::parent_pid(self_pid())
        .unwrap()
        .unwrap();
    state
        .worker_registry
        .register_progression(parent, &mine_execution.id, &state.work_db)
        .unwrap();

    for (verb, payload) in [
        (
            "ListRuns",
            serde_json::json!({"type": "list_runs", "execution_id": other_execution.id}),
        ),
        ("GetRun", serde_json::json!({"type": "get_run", "id": other_run.id})),
    ] {
        let request = serde_json::json!({"request_id": "scope", "payload": payload}).to_string();
        let parsed = round_trip(state.clone(), Some(self_pid()), &request).await;
        assert_eq!(parsed["payload"]["type"], "worker_tier_denied", "{verb}");
        let denial = &parsed["payload"]["denial"];
        assert_eq!(denial["verb"], verb);
        assert_eq!(denial["reason"], "progression_scope", "{verb}");
        assert!(denial["use_instead"].is_null(), "{verb}: {denial}");
        let message = denial["message"].as_str().unwrap();
        assert!(!message.contains("boss propose blocked"), "{message}");
        assert!(!message.contains("worker sessions"), "{message}");
        assert!(message.contains("progression sessions"), "{message}");
    }
}

#[test]
fn worker_tier_gate_handoff_write_is_audited() {
    let _audit = boss_engine_runtime::audit::lock_audit_globals_for_tests();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pid = runtime.block_on(async {
        let (server_state, dir) = enforcing_state("exec_handoff_worker");
        server_state
            .work_db
            .record_coordinator_tmux_spawn_intent("boss-coordinator", "token", "opus", None)
            .unwrap();
        let credential = server_state
            .work_db
            .coordinator_handoff_authorization()
            .unwrap()
            .unwrap();
        // Wait for the child itself to report readiness, then keep it alive
        // through the audit. On macOS /bin/sh re-execs the selected shell:
        // seeing the launcher's argv does not mean that exec has finished,
        // and reading argv during it can report "unavailable".
        let mut child = boss_engine_runtime::test_support::spawn_setsid_sleeper(dir.path(), |command| {
            command.args(["boss", "handoff", "write", "--authorization", credential.as_str(), "-"]);
        });
        let pid = child.id() as libc::pid_t;
        server_state.worker_registry.unregister(self_pid());
        server_state
            .worker_registry
            .register(pid, "exec_handoff_worker".to_owned());
        let request = serde_json::json!({
            "request_id": "handoff-write",
            "payload": {
                "type": "set_coordinator_handoff",
                "body": "should never land",
                "authorization": credential,
            },
        })
        .to_string();
        let parsed = round_trip(server_state.clone(), Some(pid), &request).await;
        child.kill().ok();
        let _ = child.wait();
        assert_eq!(parsed["payload"]["type"], "worker_tier_denied");
        assert_eq!(parsed["payload"]["denial"]["verb"], "SetCoordinatorHandoff");
        assert_eq!(parsed["payload"]["denial"]["reason"], "coordinator_only");
        match server_state.work_db.coordinator_handoff_state() {
            boss_engine_storage_values::HandoffState::Missing => {}
            other => panic!("a denied worker write must not persist: {other:?}"),
        }
        (pid, credential)
    });
    let (pid, credential) = pid;
    let log = std::fs::read_to_string(boss_engine_runtime::audit::default_audit_log_path().unwrap()).unwrap();
    let events: Vec<serde_json::Value> = log.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let denial = events
        .iter()
        .rev()
        .find(|event| event["event"] == "coordinator_handoff_rejected" && event["reason"] == "worker-tier denial")
        .unwrap_or_else(|| panic!("missing worker-tier denial audit in {log}"));
    assert_eq!(denial["pid"], pid as u32);
    assert_eq!(denial["run_id"], "exec_handoff_worker");
    assert_eq!(denial["caller"]["parent_chain"][0], pid as u32);
    let argv = denial["caller"]["argv"].as_str().unwrap();
    assert!(
        !argv.contains(&credential),
        "the real credential must be redacted from argv: {argv}"
    );
    assert!(
        argv.contains("--authorization [redacted]"),
        "the presented credential is redacted in place: {argv}"
    );
}

#[tokio::test]
async fn critical_update_handler_refuses_worker_and_accepts_human_peer() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let chore = boss_engine_runtime::test_support::create_test_chore(&state.work_db, product.id, "Priority");
    let request = serde_json::json!({
        "request_id": "critical-update",
        "payload": {
            "type": "update_work_item", "id": chore.id,
            "patch": { "priority": "critical" }
        }
    })
    .to_string();
    state.worker_registry.register(self_pid(), "exec_worker".to_owned());
    let refused = round_trip(state.clone(), Some(self_pid()), &request).await;
    assert_eq!(refused["payload"]["type"], "work_error");
    assert!(refused.to_string().contains("`worker`"), "{refused}");
    let WorkItem::Chore(unchanged) = state.work_db.get_work_item(&chore.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(unchanged.priority, "medium");

    state.worker_registry.unregister(self_pid());
    let accepted = round_trip(state.clone(), Some(self_pid()), &request).await;
    assert_eq!(accepted["payload"]["type"], "work_item_updated", "{accepted}");
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&chore.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(updated.priority, "critical");
    assert_eq!(updated.critical_set_by.as_deref(), Some("human"));
}

fn park_payload(request_id: &str, id: &str, parked: bool) -> String {
    serde_json::json!({
        "request_id": request_id,
        "payload": { "type": "park_work_item", "id": id, "parked": parked, "reason": "not now" }
    })
    .to_string()
}

fn parking_update_payload(request_id: &str, id: &str, parked: bool) -> String {
    serde_json::json!({
        "request_id": request_id,
        "payload": { "type": "update_work_item", "id": id, "patch": { "parked": parked } }
    })
    .to_string()
}

fn assert_caller_tier_refusal(parsed: &serde_json::Value, tier: &str) {
    assert_eq!(parsed["payload"]["type"], "work_error", "{parsed}");
    let message = parsed.to_string();
    assert!(message.contains("parking is the owner's decision"), "{message}");
    assert!(message.contains(&format!("`{tier}`")), "{message}");
}

#[tokio::test]
async fn worker_and_progression_peers_are_refused_park_even_with_the_tier_gate_off() {
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Park me");
    let id = chore.id.clone();

    state.worker_registry.register(self_pid(), "exec_worker".to_owned());
    // The handler-side classify_peer gate is what stops a worker when the
    // optional verb table is off; resolve_status_actor would map this pid
    // to `human` and WorkDb would otherwise accept the write.
    assert!(work_items::refuse_agent_parking(&state, Some(self_pid())).is_err());
    for (request_id, payload) in [
        ("park-worker", park_payload("park-worker", &id, true)),
        ("update-worker", parking_update_payload("update-worker", &id, true)),
        ("unpark-worker", park_payload("unpark-worker", &id, false)),
    ] {
        let refused = round_trip(state.clone(), Some(self_pid()), &payload).await;
        assert_eq!(refused["request_id"], request_id);
        assert_caller_tier_refusal(&refused, "worker");
        assert!(
            !state.work_db.is_parked(&id).unwrap(),
            "a refused park must write nothing"
        );
    }
    state.worker_registry.unregister(self_pid());

    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&id)
                .kind(boss_protocol::ExecutionKind::TaskImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let parent = boss_engine_runtime::worker_registry::parent_pid(self_pid())
        .unwrap()
        .unwrap();
    state
        .worker_registry
        .register_progression(parent, &execution.id, &state.work_db)
        .unwrap();
    // Progression always hits the verb table first, so ParkWorkItem never
    // reaches the handler. The handler gate still names this peer, matching
    // the worker path, and the RPC still writes nothing.
    let handler_err = work_items::refuse_agent_parking(&state, Some(self_pid())).unwrap_err();
    assert!(
        handler_err.to_string().contains("parking is the owner's decision"),
        "{handler_err}"
    );
    assert!(handler_err.to_string().contains("`progression`"), "{handler_err}");
    for payload in [
        park_payload("park-prog", &id, true),
        parking_update_payload("update-prog", &id, true),
        park_payload("unpark-prog", &id, false),
    ] {
        let refused = round_trip(state.clone(), Some(self_pid()), &payload).await;
        assert_eq!(refused["payload"]["type"], "worker_tier_denied", "{refused}");
        assert_eq!(refused["payload"]["denial"]["reason"], "progression_scope");
        assert!(
            !state.work_db.is_parked(&id).unwrap(),
            "a refused park must write nothing"
        );
    }
    state.worker_registry.unregister(parent);
}

#[tokio::test]
async fn human_and_coordinator_peers_can_park_and_unpark() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let human_chore =
        boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id.clone(), "Human park");
    let boss_chore =
        boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Boss park");

    let parked = round_trip(
        state.clone(),
        Some(self_pid()),
        &park_payload("human-park", &human_chore.id, true),
    )
    .await;
    assert_eq!(parked["payload"]["type"], "work_item_updated", "{parked}");
    assert!(state.work_db.is_parked(&human_chore.id).unwrap());
    let unparked = round_trip(
        state.clone(),
        Some(self_pid()),
        &parking_update_payload("human-unpark", &human_chore.id, false),
    )
    .await;
    assert_eq!(unparked["payload"]["type"], "work_item_updated", "{unparked}");
    assert!(!state.work_db.is_parked(&human_chore.id).unwrap());

    state.set_boss_pid(self_pid());
    let parked = round_trip(
        state.clone(),
        Some(self_pid()),
        &park_payload("boss-park", &boss_chore.id, true),
    )
    .await;
    assert_eq!(parked["payload"]["type"], "work_item_updated", "{parked}");
    assert!(state.work_db.is_parked(&boss_chore.id).unwrap());
    let unparked = round_trip(
        state.clone(),
        Some(self_pid()),
        &park_payload("boss-unpark", &boss_chore.id, false),
    )
    .await;
    assert_eq!(unparked["payload"]["type"], "work_item_updated", "{unparked}");
    assert!(!state.work_db.is_parked(&boss_chore.id).unwrap());
}

#[tokio::test]
async fn parking_an_in_review_item_does_not_force_release_a_live_execution() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "In review");
    state
        .work_db
        .update_work_item(
            &chore.id,
            boss_protocol::WorkItemPatch::builder().status("in_review").build(),
        )
        .unwrap();
    let execution_id = boss_engine_runtime::test_support::create_spawned_execution(&state.work_db, &chore.id, 4242);
    let before = state.work_db.get_execution(&execution_id).unwrap();
    assert_eq!(before.status, boss_protocol::ExecutionStatus::Running);
    let lease_before = before.cube_lease_id.clone();
    assert!(
        lease_before.is_some(),
        "fixture must hold a lease or this test proves nothing"
    );

    for (request_id, parked) in [("park-live", true), ("unpark-live", false)] {
        let parsed = round_trip(
            state.clone(),
            Some(self_pid()),
            &park_payload(request_id, &chore.id, parked),
        )
        .await;
        assert_eq!(parsed["payload"]["type"], "work_item_updated", "{parsed}");
        tokio::task::yield_now().await;
        let after = state.work_db.get_execution(&execution_id).unwrap();
        assert_eq!(after.status, boss_protocol::ExecutionStatus::Running);
        assert_eq!(after.cube_lease_id, lease_before);
    }
}

/// A classified worker connection still allows taxonomy reads and still
/// refuses taxonomy writes with the same redirect. The contract table must
/// not change what the authenticated-connection gate returns.
#[test]
fn worker_connection_keeps_taxonomy_reads_and_redirects_taxonomy_writes() {
    let (server_state, _dir) = enforcing_state("exec_abc");
    let class = server_state.classify_peer(Some(self_pid()));
    assert!(class.is_worker());
    assert!(
        server_state
            .worker_tier_denial(&class, &FrontendRequest::ListProducts)
            .is_none()
    );
    let denial = server_state
        .worker_tier_denial(
            &class,
            &FrontendRequest::CreateTask {
                input: boss_protocol::CreateTaskInput::builder()
                    .product_id("prod_1")
                    .project_id("proj_1")
                    .name("Something")
                    .build(),
            },
        )
        .expect("CreateTask must stay denied at worker tier");
    assert_eq!(denial.reason, WorkerTierDenialReason::MutatingTaxonomy);
    assert_eq!(denial.use_instead.as_deref(), Some("boss propose followup-task"));
}

/// Progression stays a narrower surface than worker: a sanctioned worker write
/// is still refused, and a taxonomy read still passes, without trusting a
/// tier in the request payload.
#[test]
fn progression_connection_allows_reads_and_denies_worker_only_writes() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let item = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Stuck");
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::TaskImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let parent = boss_engine_runtime::worker_registry::parent_pid(self_pid())
        .unwrap()
        .unwrap();
    state
        .worker_registry
        .register_progression(parent, &execution.id, &state.work_db)
        .unwrap();
    let class = state.classify_peer(Some(self_pid()));
    assert!(class.is_progression());
    assert!(
        state
            .worker_tier_denial(&class, &FrontendRequest::GetWorkItem { id: item.id.clone() })
            .is_none()
    );
    let denial = state
        .worker_tier_denial(
            &class,
            &FrontendRequest::CreateAutomationTask {
                automation_id: "auto_1".into(),
                name: "Fix".into(),
                description: None,
                target_files: vec![],
                target_symbols: vec![],
            },
        )
        .expect("CreateAutomationTask must stay denied at progression tier");
    assert_eq!(denial.reason, WorkerTierDenialReason::ProgressionScope);
    assert!(denial.use_instead.is_none());
}

struct ParentBranchChecker;

impl boss_work_db::PrStateChecker for ParentBranchChecker {
    fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        Ok(boss_work_db::PrOpenState::Open)
    }
    fn base_verdict(&self, _: &str) -> anyhow::Result<boss_work_db::PrBaseVerdict> {
        Ok(boss_work_db::PrBaseVerdict::Refused(
            "PR targets `feature/parent`, but managed work must land in `main`".to_owned(),
        ))
    }
}

/// A worker `pr_url` patch against a PR on a non-default base is refused with
/// the plain reason (not a Debug-printed `Result`), and the binding is not stored.
#[tokio::test]
async fn worker_pr_url_patch_refuses_non_default_base_with_a_readable_message() {
    let (state, _dir) = test_server_state_with_pr_state_checker(Arc::new(ParentBranchChecker));
    state.worker_registry.register(self_pid(), "worker");
    let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, product.id, "Bind");
    let sink = make_session_sink();
    let dispatch = {
        let mut ctx = state.dispatch_ctx(&sink, "session-worker-pr", "req-worker-pr");
        ctx.peer_pid = Some(self_pid());
        ctx
    };
    let patch = boss_protocol::WorkItemPatch {
        pr_url: Some("https://github.com/example/repo/pull/9".into()),
        ..Default::default()
    };
    app::work_items::apply_work_item_patch(dispatch, chore.id.clone(), patch).await;
    sink.close();
    let FrontendEvent::WorkError { message } = sink.next().await.expect("the handler must answer").payload else {
        panic!("expected WorkError")
    };
    assert!(
        message.starts_with("PR binding refused: PR targets `feature/parent`"),
        "{message}"
    );
    assert!(!message.contains("Ok(") && !message.contains("Err("), "{message}");
    let WorkItem::Chore(task) = state.work_db.get_work_item(&chore.id).unwrap() else {
        panic!("chore")
    };
    assert!(task.pr_url.is_none());
    state.worker_registry.unregister(self_pid());
}
