use super::*;

#[test]
fn source_details_survive_early_and_late_usage_updates_without_leaking_into_next_turn() {
    for kind in ["peer", "task-notification", "future-agent-source"] {
        for late in [false, true] {
            let mut reducer = ConversationReducer::new(CredentialRedactor::new(TEST_SECRET));
            let start = |seq, id| {
                update_record(
                    seq,
                    json!({
                        "sessionUpdate":"async_task_spawned", "asyncTaskId":id, "taskType":"turn", "name":"Working"
                    }),
                )
            };
            let end = |seq, id| {
                update_record(
                    seq,
                    json!({
                        "sessionUpdate":"async_task_state_update", "asyncTaskId":id, "state":"completed"
                    }),
                )
            };
            reducer.apply_record(&start(1, "first"));
            let usage = update_record(
                if late { 4 } else { 2 },
                json!({
                    "sessionUpdate":"usage_update", "used":100, "size":1000,
                    "_meta":{"_claude/origin":{"kind":kind, "name":"Build review", "body":format!("Report {TEST_SECRET}")}}
                }),
            );
            if !late {
                reducer.apply_record(&usage);
            }
            reducer.apply_record(&end(3, "first"));
            if late {
                reducer.apply_record(&usage);
            }
            reducer.apply_record(&start(5, "second"));
            reducer.apply_record(&end(6, "second"));
            let boundaries: Vec<_> = reducer
                .items()
                .iter()
                .filter_map(|item| {
                    if let CoordinatorChatItemKind::TurnBoundary(boundary) = &item.kind {
                        Some(boundary)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(boundaries.len(), 2);
            let detail = boundaries[0].origin_detail.as_deref().unwrap();
            assert!(!detail.contains(TEST_SECRET));
            let fields: serde_json::Value = serde_json::from_str(detail).unwrap();
            assert_eq!(fields["name"], "Build review");
            assert_eq!(fields["body"], format!("Report {REDACTED_PLACEHOLDER}"));
            assert!(boundaries[1].origin_detail.is_none());
        }
    }
}

#[test]
fn older_projections_replay_to_recover_discarded_source_details() {
    use crate::snapshot::{UnsentDispatchPolicy, recover_from_slices};

    let records = read_records(BG_FIXTURE.as_bytes()).unwrap();
    let live = replay_records(&records, CredentialRedactor::none());
    let mut old = serde_json::to_value(live.snapshot()).unwrap();
    old["schema_version"] = json!(3);
    for item in old["items"].as_array_mut().unwrap() {
        item["kind"].as_object_mut().unwrap().remove("origin_detail");
    }
    let bytes = serde_json::to_vec(&old).unwrap();
    let recovered = recover_from_slices(
        &records,
        &[],
        Some(&bytes),
        CredentialRedactor::none(),
        DEFAULT_TOOL_TEXT_LIMIT,
        UnsentDispatchPolicy::ReconcileNow,
    );
    assert_eq!(recovered.wire_records_replayed, records.len());
    let detail = recovered
        .reducer
        .items()
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::TurnBoundary(boundary)
                if boundary.origin == Some(CoordinatorChatTurnOrigin::TaskNotification) =>
            {
                boundary.origin_detail.as_deref()
            }
            _ => None,
        })
        .unwrap();
    let fields: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(fields["producer"], "session-task");
    assert_eq!(fields["runId"], "0mwxrt7l2-63594418");
    assert_eq!(fields["description"], "BACKGROUND-DONE-58");
    assert_eq!(fields["name"], "Run background echo");
    assert_eq!(fields["toolCallId"], "toolu_01Gn6NL2R1tvsumQYQx4uKrk");
    assert_eq!(fields["agentId"], "toolu_01Gn6NL2R1tvsumQYQx4uKrk");
    assert_eq!(recovered.reducer.items(), live.items());
}

#[test]
fn background_launch_correlation_handles_concurrent_launches_and_snapshot_recovery() {
    use crate::snapshot::{UnsentDispatchPolicy, recover_from_slices};

    let mut reducer = ConversationReducer::new(CredentialRedactor::new(TEST_SECRET));
    let launch_a = update_record(
        1,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tool-a",
            "name": "Agent",
            "title": "Run audit",
            "kind": "think",
            "status": "pending",
            "rawInput": { "description": format!("Audit {TEST_SECRET}"), "run_in_background": true }
        }),
    );
    let launch_b = update_record(
        2,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tool-b",
            "name": "Agent",
            "title": "Check lint",
            "kind": "think",
            "status": "pending",
            "rawInput": { "description": "Check lint", "run_in_background": true }
        }),
    );
    reducer.apply_record(&launch_a);
    reducer.apply_record(&launch_b);

    // Snapshot while both launches are pending, then restore and continue.
    let snap_bytes = serde_json::to_vec(&reducer.snapshot()).unwrap();
    let tail = vec![
        // Ambiguous session-task without matching id must not guess between A and B.
        update_record(
            3,
            json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "turn-ambiguous",
                "taskType": "turn",
                "description": "OUTPUT-X"
            }),
        ),
        update_record(
            4,
            json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "turn-ambiguous",
                "state": "completed"
            }),
        ),
        update_record(
            5,
            json!({
                "sessionUpdate": "usage_update",
                "used": 100,
                "size": 1000,
                "_meta": { "_claude/origin": { "kind": "task-notification", "producer": "session-task", "runId": "unknown-run" } }
            }),
        ),
        // Exact match on tool-use-id correlates launch B and removes it from pending.
        update_record(
            6,
            json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "turn-b",
                "taskType": "turn",
                "description": "LINT-OK"
            }),
        ),
        update_record(
            7,
            json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "turn-b",
                "state": "completed"
            }),
        ),
        update_record(
            8,
            json!({
                "sessionUpdate": "usage_update",
                "used": 110,
                "size": 1000,
                "_meta": { "_claude/origin": { "kind": "task-notification", "producer": "session-task", "tool-use-id": "tool-b" } }
            }),
        ),
        // Now only launch A remains, so the next session-task correlates with A (redacted).
        update_record(
            9,
            json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "turn-a",
                "taskType": "turn",
                "description": "AUDIT-OK"
            }),
        ),
        update_record(
            10,
            json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "turn-a",
                "state": "completed"
            }),
        ),
        update_record(
            11,
            json!({
                "sessionUpdate": "usage_update",
                "used": 120,
                "size": 1000,
                "_meta": { "_claude/origin": { "kind": "task-notification", "producer": "session-task", "runId": "late-run" } }
            }),
        ),
    ];
    let mut all_records = vec![launch_a, launch_b];
    all_records.extend(tail);
    let recovered = recover_from_slices(
        &all_records,
        &[],
        Some(&snap_bytes),
        CredentialRedactor::new(TEST_SECRET),
        DEFAULT_TOOL_TEXT_LIMIT,
        UnsentDispatchPolicy::ReconcileNow,
    );
    let boundaries: Vec<serde_json::Value> = recovered
        .reducer
        .items()
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::TurnBoundary(b) => b
                .origin_detail
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok()),
            _ => None,
        })
        .collect();
    assert_eq!(boundaries.len(), 3);
    assert!(boundaries[0].get("agentId").is_none());
    assert!(boundaries[0].get("name").is_none());
    assert_eq!(boundaries[1]["agentId"], "tool-b");
    assert_eq!(boundaries[1]["name"], "Check lint");
    assert_eq!(boundaries[1]["description"], "LINT-OK");
    assert_eq!(boundaries[2]["agentId"], "tool-a");
    assert_eq!(boundaries[2]["name"], format!("Audit {REDACTED_PLACEHOLDER}"));
    assert_eq!(boundaries[2]["description"], "AUDIT-OK");
}

#[test]
fn origin_detail_redacts_json_escaped_secrets_and_bounds_oversized_body() {
    let escaped_secret = "tok\"en\\with\nnewline";
    let mut reducer = ConversationReducer::with_tool_text_limit(CredentialRedactor::new(escaped_secret), 64);
    reducer.apply_record(&update_record(
        1,
        json!({
            "sessionUpdate": "async_task_spawned",
            "asyncTaskId": "turn-1",
            "taskType": "turn",
            "description": format!("Task {escaped_secret}")
        }),
    ));
    let huge_body = format!("prefix {escaped_secret} {}", "x".repeat(256));
    reducer.apply_record(&update_record(
        2,
        json!({
            "sessionUpdate": "async_task_state_update",
            "asyncTaskId": "turn-1",
            "state": "completed"
        }),
    ));
    reducer.apply_record(&update_record(
        3,
        json!({
            "sessionUpdate": "usage_update",
            "used": 100,
            "size": 1000,
            "_meta": {
                "_claude/origin": {
                    "kind": "task-notification",
                    "producer": "session-task",
                    "runId": "run-123",
                    "body": huge_body
                }
            }
        }),
    ));
    let detail = reducer
        .items()
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::TurnBoundary(boundary) => boundary.origin_detail.as_deref(),
            _ => None,
        })
        .unwrap();
    assert!(!detail.contains("tok"));
    assert!(!detail.contains("newline"));
    let fields: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(fields["description"], format!("Task {REDACTED_PLACEHOLDER}"));
    assert_eq!(fields["producer"], "session-task");
    assert_eq!(fields["runId"], "run-123");
    let body = fields["body"].as_str().unwrap();
    assert!(body.starts_with(&format!("prefix {REDACTED_PLACEHOLDER} ")));
    assert!(body.len() < 160, "expected bounded body, got {} bytes", body.len());
}

#[test]
fn native_agent_report_keeps_only_the_incoming_root_copy_without_opening_a_turn() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::new(TEST_SECRET));
    reducer.apply_record(&record(
        1,
        Direction::ToAgent,
        json!({
            "jsonrpc":"2.0", "id":1, "method":"session/new", "params":{}
        }),
    ));
    reducer.apply_record(&record(
        2,
        Direction::FromAgent,
        json!({
            "jsonrpc":"2.0", "id":1, "result":{"sessionId":"root"}
        }),
    ));
    let mut update = |seq, session, body| {
        reducer.apply_record(&record(
            seq,
            Direction::FromAgent,
            json!({
                "jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":session, "update":body}
            }),
        ));
    };
    update(
        3,
        "root",
        json!({
            "sessionUpdate":"subagent_spawned", "subagentSessionId":"child", "name":"Check build configuration"
        }),
    );
    let report = json!({
        "sessionUpdate":"session_message", "messageId":"report", "senderSessionId":"child",
        "recipientSessionId":"root", "content":[{"type":"text", "text":format!("Report {TEST_SECRET}")}]
    });
    update(4, "child", report.clone());
    update(5, "root", report);
    let messages: Vec<_> = reducer
        .items()
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::Message(message) => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, CoordinatorChatMessageRole::Peer);
    assert_eq!(messages[0].sender.as_deref(), Some("Check build configuration"));
    assert_eq!(messages[0].text, format!("Report {REDACTED_PLACEHOLDER}"));
    assert!(
        !reducer
            .items()
            .iter()
            .any(|item| matches!(item.kind, CoordinatorChatItemKind::TurnBoundary(_)))
    );
}
