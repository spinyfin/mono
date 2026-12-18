use super::*;
use serde_json::json;

fn apply(r: &mut ConversationReducer, dir: Direction, value: Value) {
    r.apply_record(&WireRecord {
        seq: r.last_wire_seq() + 1,
        ts_ms: 1000,
        dir,
        line: value.to_string(),
        invalid: None,
    });
}

fn update(r: &mut ConversationReducer, session: &str, update: Value) {
    apply(
        r,
        Direction::FromAgent,
        json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":session, "update":update}}),
    );
}

fn reducer(name: &str) -> ConversationReducer {
    let mut r = ConversationReducer::new(CredentialRedactor::new("credential"));
    for (id, method, result) in [
        (
            1,
            "initialize",
            json!({"protocolVersion":1, "agentInfo":{"name":name,"version":"2.14.1-boss.1"}}),
        ),
        (2, "session/new", json!({"sessionId":"root"})),
    ] {
        apply(
            &mut r,
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}),
        );
        apply(
            &mut r,
            Direction::FromAgent,
            json!({"jsonrpc":"2.0","id":id,"result":result}),
        );
    }
    r
}

fn status(r: &mut ConversationReducer, session: &str, status: &str) {
    update(
        r,
        session,
        json!({"sessionUpdate":"session_info_update", "_meta":{"codex":{"threadStatus":{"type":status}}}}),
    );
}

#[test]
fn idle_is_advisory_until_prompt_result_and_cancelled_is_a_normal_boundary() {
    let mut r = reducer("@agentclientprotocol/codex-acp");
    apply(
        &mut r,
        Direction::ToAgent,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"root","prompt":[]}}),
    );
    status(&mut r, "root", "active");
    status(&mut r, "root", "idle");
    assert_eq!(r.state().phase, CoordinatorChatConnectionPhase::Working);
    apply(
        &mut r,
        Direction::FromAgent,
        json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}),
    );
    assert_eq!(r.state().phase, CoordinatorChatConnectionPhase::Idle);
    assert!(r.items().iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::TurnBoundary(b) if b.stop_reason.as_deref() == Some("cancelled"))));
    status(&mut r, "root", "idle");
    assert!(!r.queue().is_busy());
}

#[test]
fn autonomous_status_survives_snapshot_and_child_status_cannot_close_root() {
    let mut r = reducer("@agentclientprotocol/codex-acp");
    status(&mut r, "root", "active");
    assert_eq!(r.state().phase, CoordinatorChatConnectionPhase::Working);
    r = ConversationReducer::from_snapshot(r.snapshot(), CredentialRedactor::new("credential")).unwrap();
    status(&mut r, "child", "idle");
    assert_eq!(r.state().phase, CoordinatorChatConnectionPhase::Working);
    status(&mut r, "root", "idle");
    assert_eq!(r.state().phase, CoordinatorChatConnectionPhase::Idle);
    let mut claude = reducer("claude-agent-acp");
    status(&mut claude, "root", "active");
    assert_eq!(claude.state().phase, CoordinatorChatConnectionPhase::Idle);
}

#[test]
fn child_completion_is_durable_deduplicated_and_redacted() {
    let mut r = reducer("@agentclientprotocol/codex-acp");
    update(
        &mut r,
        "root",
        json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"child-credential","name":"research"}),
    );
    let completed =
        json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"child-credential","state":"completed"});
    update(&mut r, "root", completed.clone());
    let wakes = r.pending_codex_wakes();
    assert_eq!(wakes.len(), 1);
    assert!(!wakes[0].1.contains("credential"));
    r = ConversationReducer::from_snapshot(r.snapshot(), CredentialRedactor::new("credential")).unwrap();
    assert_eq!(r.pending_codex_wakes(), wakes);
    update(&mut r, "root", completed);
    assert_eq!(r.pending_codex_wakes(), wakes);
    r.acknowledge_codex_wake(PromptOrigin::EngineControl, Some(&wakes[0].0));
    assert!(r.pending_codex_wakes().is_empty());
    r = ConversationReducer::from_snapshot(r.snapshot(), CredentialRedactor::new("credential")).unwrap();
    assert!(r.pending_codex_wakes().is_empty());
}

#[test]
fn replaying_intent_before_wire_does_not_requeue_completion() {
    let mut r = reducer("codex-acp");
    r.acknowledge_codex_wake(PromptOrigin::EngineControl, Some("codex-child-wake:6"));
    update(
        &mut r,
        "root",
        json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"child","name":"research"}),
    );
    update(
        &mut r,
        "root",
        json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"child","state":"failed"}),
    );
    assert!(r.pending_codex_wakes().is_empty());
}

#[test]
fn codex_auth_notifications_keep_provider_health_without_account_details() {
    let mut r = reducer("codex-acp");
    for kind in ["account", "none"] {
        apply(
            &mut r,
            Direction::FromAgent,
            json!({"jsonrpc":"2.0", "method":"_auth/status_update",
            "params":{"authStatus":{"kind":kind,"account":{"email":"private@example.test"}}}}),
        );
    }
    assert_eq!(r.state().auth_state, CoordinatorChatAuthState::Unauthenticated);
    let snapshot = serde_json::to_string(&r.snapshot()).unwrap();
    assert!(snapshot.contains("Codex login required"));
    assert!(!snapshot.contains("private@example.test"));
    assert!(!snapshot.contains("Claude login required"));
}

#[test]
fn codex_replay_preserves_images_tools_and_nested_agent_attribution() {
    let mut r = reducer("codex-acp");
    let dir = tempfile::tempdir().unwrap();
    let mut log = crate::IntentLog::open(&dir.path().join("intent.jsonl")).unwrap();
    let queued = log
        .append_queued(
            PromptOrigin::Operator,
            "Inspect this image",
            Some("image-message".into()),
            vec![crate::PromptImageRef {
                path: "images/screenshot.png".into(),
                mime_type: "image/png".into(),
                filename: Some("screenshot.png".into()),
                byte_len: Some(100),
                pixel_width: Some(10),
                pixel_height: Some(20),
            }],
        )
        .unwrap();
    let sent = log.append_sent(queued.intent_id(), RequestId::Number(3)).unwrap();
    r.apply_intent_record(&queued);
    r.apply_intent_record(&sent);
    apply(
        &mut r,
        Direction::ToAgent,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"root","prompt":[]}}),
    );
    for (session, child) in [("root", "child"), ("child", "grandchild")] {
        update(
            &mut r,
            session,
            json!({"sessionUpdate":"subagent_spawned","subagentSessionId":child,"name":"research"}),
        );
    }
    update(
        &mut r,
        "grandchild",
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"private child prose"}}),
    );
    update(
        &mut r,
        "grandchild",
        json!({"sessionUpdate":"tool_call","toolCallId":"read-image","title":"Inspect screenshot","kind":"read","status":"in_progress"}),
    );
    update(
        &mut r,
        "root",
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Image reviewed"}}),
    );
    // A nested child's completion belongs to its parent, not a root wake.
    update(
        &mut r,
        "child",
        json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"grandchild","state":"completed"}),
    );
    assert!(r.pending_codex_wakes().is_empty());
    apply(
        &mut r,
        Direction::FromAgent,
        json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}),
    );
    let restored = ConversationReducer::from_snapshot(r.snapshot(), CredentialRedactor::new("credential")).unwrap();
    assert_eq!(restored.items(), r.items());
    assert_eq!(restored.state().phase, CoordinatorChatConnectionPhase::Idle);
    let image_message = restored
        .items()
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::Message(message)
                if message.client_message_id.as_deref() == Some("image-message") =>
            {
                Some(message)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(image_message.images[0].filename.as_deref(), Some("screenshot.png"));
    assert!(restored.items().iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::ToolCall(tool) if tool.agent_session_id.as_deref() == Some("grandchild"))));
    assert!(restored.items().iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::Agent(agent) if agent.session_id == "grandchild" && agent.parent_session_id.as_deref() == Some("child") && agent.status == CoordinatorChatAgentStatus::Completed)));
    let projection = serde_json::to_string(restored.items()).unwrap();
    assert!(projection.contains("Image reviewed"));
    assert!(!projection.contains("private child prose"));
}

#[test]
fn native_background_modes_survive_turn_end_completion_and_resumed_generation() {
    for capability in [false, true] {
        let mut r = reducer("codex-acp");
        r.state.supports_native_subagent_launch_mode = capability;
        for (id, mode) in [
            ("child", Some("background")),
            ("missing", None),
            ("future", Some("future")),
        ] {
            update(
                &mut r,
                "root",
                json!({"sessionUpdate":"subagent_spawned",
                "subagentSessionId":id,"name":"Inspect","launchMode":mode}),
            );
        }
        update(
            &mut r,
            "root",
            json!({"sessionUpdate":"subagent_state_update",
            "subagentSessionId":"child","state":"completed"}),
        );
        update(
            &mut r,
            "root",
            json!({"sessionUpdate":"subagent_spawned",
            "subagentSessionId":"child:generation:2","name":"Inspect","launchMode":"background"}),
        );
        update(
            &mut r,
            "root",
            json!({"sessionUpdate":"tool_call","toolCallId":"wait",
            "title":"Wait for agents","status":"in_progress"}),
        );
        let restored = ConversationReducer::from_snapshot(r.snapshot(), CredentialRedactor::none()).unwrap();
        for id in ["child", "child:generation:2", "missing", "future"] {
            let CoordinatorChatItemKind::Agent(agent) = &restored.items()[restored.agent_index(id).unwrap()].kind
            else {
                panic!()
            };
            let known = capability && id.starts_with("child");
            assert_eq!(
                agent.launch_mode,
                if known {
                    boss_protocol::CoordinatorChatAgentLaunchMode::Background
                } else {
                    boss_protocol::CoordinatorChatAgentLaunchMode::Unknown
                }
            );
            assert_eq!(
                agent.status,
                if id == "child" {
                    CoordinatorChatAgentStatus::Completed
                } else {
                    CoordinatorChatAgentStatus::Running
                }
            );
        }
        assert!(restored.items().iter().any(|item| matches!(&item.kind,
            CoordinatorChatItemKind::ToolCall(tool) if tool.tool_call_id == "wait")));
    }
}
