use super::*;
use serde_json::json;

fn update(session: &str, update: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":update}})
}

fn records(terminal: &str) -> Vec<WireRecord> {
    // AIR nativeSubagentSessions frames from the bundled adapter's contract.
    // The Agent launch itself is replaced by subagent_spawned, not completed
    // at the coordinator's prompt response.
    let frames = vec![
        json!({"jsonrpc":"2.0","id":0,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":0,"result":{"sessionId":"root"}}),
        json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"root","prompt":[]}}),
        update(
            "root",
            json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"child","name":"Check build","task":"Run checks","capabilities":{}}),
        ),
        update(
            "root",
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Launched."}}),
        ),
        json!({"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}),
        update(
            "child",
            json!({"sessionUpdate":"tool_call","toolCallId":"bash","name":"Bash","title":"bazel test","status":"pending","kind":"execute","_meta":{"claudeCode":{"parentToolUseId":"launch"}}}),
        ),
        update(
            "child",
            json!({"sessionUpdate":"tool_call_update","toolCallId":"bash","status":"completed"}),
        ),
        update(
            "child",
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Child prose must not appear as coordinator prose."}}),
        ),
        update("child", json!({"sessionUpdate":"usage_update","used":999,"size":1000})),
        update(
            "root",
            json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"child","state":terminal}),
        ),
    ];
    frames
        .into_iter()
        .enumerate()
        .map(|(index, frame)| WireRecord {
            seq: index as u64 + 1,
            ts_ms: 1000 * (index as u64 + 1),
            dir: if index == 0 || index == 2 {
                Direction::ToAgent
            } else {
                Direction::FromAgent
            },
            line: frame.to_string(),
            invalid: None,
        })
        .collect()
}

#[test]
fn background_lifecycle_and_attribution_survive_every_snapshot_boundary() {
    for (terminal, expected) in [
        ("completed", CoordinatorChatAgentStatus::Completed),
        ("failed", CoordinatorChatAgentStatus::Failed),
        ("stopped", CoordinatorChatAgentStatus::Stopped),
        ("cancelled", CoordinatorChatAgentStatus::Stopped),
        ("disconnected", CoordinatorChatAgentStatus::Unknown),
    ] {
        let records = records(terminal);
        let mut live = ConversationReducer::new(CredentialRedactor::none());
        for record in &records {
            live.apply_record(record);
            if (4..11).contains(&record.seq) {
                let idx = live.agent_index("child").unwrap();
                let CoordinatorChatItemKind::Agent(agent) = &live.items()[idx].kind else {
                    panic!()
                };
                assert_eq!(agent.status, CoordinatorChatAgentStatus::Running);
                assert_eq!(agent.ended_ts_ms, None);
            }
            if record.seq >= 6 {
                assert_eq!(live.state().phase, CoordinatorChatConnectionPhase::Idle);
            }
        }
        assert_eq!(
            live.items().len(),
            5,
            "session notice, agent, coordinator reply, boundary, and child tool"
        );
        let idx = live.agent_index("child").unwrap();
        let CoordinatorChatItemKind::Agent(agent) = &live.items()[idx].kind else {
            panic!()
        };
        assert_eq!(agent.status, expected);
        assert_eq!(
            agent.ended_ts_ms,
            (expected != CoordinatorChatAgentStatus::Unknown).then_some(11000)
        );
        assert_eq!(agent.latest_activity.as_deref(), Some("bazel test · completed"));
        assert!(
            live.state().usage.is_none(),
            "child usage must not overwrite coordinator context"
        );
        let tools: Vec<_> = live
            .items()
            .iter()
            .filter_map(|item| match &item.kind {
                CoordinatorChatItemKind::ToolCall(tool) => Some(tool),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].agent_session_id.as_deref(), Some("child"));
        assert_eq!(tools[0].parent_tool_call_id.as_deref(), Some("launch"));
        for split in 0..=records.len() {
            let prefix = replay_records(&records[..split], CredentialRedactor::none());
            let encoded = serde_json::to_vec(&prefix.snapshot()).unwrap();
            let snapshot = serde_json::from_slice(&encoded).unwrap();
            let mut restored = ConversationReducer::from_snapshot(snapshot, CredentialRedactor::none()).unwrap();
            for record in &records[split..] {
                restored.apply_record(record);
            }
            assert_eq!(restored.items(), live.items(), "snapshot split {split}");
            assert_eq!(restored.state(), live.state());
        }
    }
}

#[test]
fn nested_agents_and_orphan_updates_use_session_attribution_without_flushing_root() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    for record in &records("completed")[..5] {
        reducer.apply_record(record);
    }
    let updates = [
        update(
            "child",
            json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"nested","name":"Nested check","capabilities":{}}),
        ),
        update(
            "nested",
            json!({"sessionUpdate":"tool_call_update","toolCallId":"orphan","title":"Compact child context","status":"completed","name":"compact","_meta":{"jetbrains":{"air":{"contextCompaction":{"version":1}}}}}),
        ),
        update(
            "child",
            json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"nested","state":"completed"}),
        ),
    ];
    for (i, frame) in updates.iter().enumerate() {
        reducer.apply_record(&WireRecord {
            seq: 6 + i as u64,
            ts_ms: 6000 + i as u64,
            dir: Direction::FromAgent,
            line: frame.to_string(),
            invalid: None,
        });
    }
    assert!(reducer.in_progress_message().is_some());
    let idx = reducer.agent_index("nested").unwrap();
    let CoordinatorChatItemKind::Agent(agent) = &reducer.items()[idx].kind else {
        panic!()
    };
    assert_eq!(agent.parent_session_id.as_deref(), Some("child"));
    assert_eq!(agent.status, CoordinatorChatAgentStatus::Completed);
    let tool = reducer
        .items()
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::ToolCall(tool) => Some(tool),
            _ => None,
        })
        .unwrap();
    assert_eq!(tool.agent_session_id.as_deref(), Some("nested"));
    assert!(tool.parent_tool_call_id.is_none(), "do not fabricate a parent tool id");
}

#[test]
fn foreground_agent_finishes_before_parent_turn_and_redacts_its_labels() {
    let mut frames = records("completed");
    let response = frames.remove(5);
    frames.push(response);
    for (index, record) in frames.iter_mut().enumerate() {
        record.seq = index as u64 + 1;
    }
    let redactor = CredentialRedactor::new("build");
    let mut reducer = ConversationReducer::new(redactor.clone());
    for frame in &frames[..frames.len() - 1] {
        reducer.apply_record(frame);
    }
    assert_eq!(reducer.state().phase, CoordinatorChatConnectionPhase::Working);
    let idx = reducer.agent_index("child").unwrap();
    let CoordinatorChatItemKind::Agent(agent) = &reducer.items()[idx].kind else {
        panic!()
    };
    assert_eq!(agent.status, CoordinatorChatAgentStatus::Completed);
    assert!(!agent.name.contains("build"));
    reducer.apply_record(frames.last().unwrap());
    assert_eq!(reducer.state().phase, CoordinatorChatConnectionPhase::Idle);
    let mut restored = ConversationReducer::from_snapshot(reducer.snapshot(), redactor).unwrap();
    // A duplicate spawn on replay cannot create another row or reset status.
    let mut duplicate = frames[3].clone();
    duplicate.seq = 100;
    restored.apply_record(&duplicate);
    assert_eq!(restored.items(), reducer.items());
}

#[test]
fn child_permissions_preserve_open_coordinator_stream() {
    for session in ["child", "unannounced"] {
        let mut reducer = ConversationReducer::new(CredentialRedactor::none());
        for record in &records("completed")[..5] {
            reducer.apply_record(record);
        }
        let stream = reducer.in_progress_message().unwrap();
        reducer.apply_record(&WireRecord {
            seq: 6,
            ts_ms: 6000,
            dir: Direction::FromAgent,
            line: json!({"jsonrpc":"2.0","id":22,"method":"session/request_permission",
                "params":{"sessionId":session,"toolCall":{"toolCallId":"permission-tool","title":"Read file","kind":"read"},
                "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}).to_string(),
            invalid: None,
        });
        assert_eq!(reducer.in_progress_message(), Some(stream));
        assert!(
            reducer
                .items()
                .iter()
                .any(|item| matches!(item.kind, CoordinatorChatItemKind::PermissionRequest(_)))
        );
    }
}

#[test]
fn unannounced_session_traffic_never_becomes_coordinator_activity() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    for record in &records("completed")[..5] {
        reducer.apply_record(record);
    }
    let before = reducer.items().to_vec();
    let stream = reducer.in_progress_message();
    for (index, frame) in [
        update("unannounced", json!({"sessionUpdate":"tool_call","toolCallId":"unknown-tool","title":"Child tool","kind":"execute","status":"pending"})),
        update("unannounced", json!({"sessionUpdate":"tool_call_update","toolCallId":"unknown-tool","status":"completed"})),
        update("unannounced", json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Child prose"}})),
        update("root", json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"missing","state":"completed"})),
    ].iter().enumerate() {
        reducer.apply_record(&WireRecord {
            seq: 6 + index as u64, ts_ms: 6000, dir: Direction::FromAgent,
            line: frame.to_string(), invalid: None,
        });
    }
    assert_eq!(reducer.items(), before);
    assert_eq!(reducer.in_progress_message(), stream);
    assert!(reducer.agent_index("missing").is_none());
}

#[test]
fn launch_modes_and_late_updates_survive_snapshots_without_changing_lifecycle() {
    for capability in [false, true] {
        for mode in ["foreground", "background", "unknown", "future"] {
            let mut reducer = ConversationReducer::new(CredentialRedactor::none());
            reducer.state.supports_native_subagent_launch_mode = capability;
            let frames = [
                json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"child","name":"Inspect source","launchMode":mode}),
                json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"child","state":"completed"}),
                json!({"sessionUpdate":"subagent_launch_update","subagentSessionId":"child","launchMode":"foreground"}),
            ];
            for (index, frame) in frames.into_iter().enumerate() {
                let record = WireRecord {
                    seq: index as u64 + 1,
                    ts_ms: 1000 * (index as u64 + 1),
                    dir: Direction::FromAgent,
                    line: update("root", frame).to_string(),
                    invalid: None,
                };
                reducer.apply_record(&record);
                let CoordinatorChatItemKind::Agent(agent) = &reducer.items()[0].kind else {
                    panic!()
                };
                let expected = if !capability {
                    CoordinatorChatAgentLaunchMode::Unknown
                } else if index == 2 || mode == "foreground" {
                    CoordinatorChatAgentLaunchMode::Foreground
                } else if mode == "background" {
                    CoordinatorChatAgentLaunchMode::Background
                } else {
                    CoordinatorChatAgentLaunchMode::Unknown
                };
                assert_eq!(agent.launch_mode, expected);
                assert_eq!(
                    agent.status,
                    if index == 0 {
                        CoordinatorChatAgentStatus::Running
                    } else {
                        CoordinatorChatAgentStatus::Completed
                    }
                );
                assert_eq!(agent.ended_ts_ms, if index == 0 { None } else { Some(2000) });
                assert_eq!(reducer.items().len(), 1);
                let encoded = serde_json::to_vec(&reducer.snapshot()).unwrap();
                reducer = ConversationReducer::from_snapshot(
                    serde_json::from_slice(&encoded).unwrap(),
                    CredentialRedactor::none(),
                )
                .unwrap();
            }
        }
    }
}

#[test]
fn a_resumed_agent_is_a_background_card_that_owns_its_tool_calls() {
    let spawned = |session: &str| {
        update(
            "root",
            json!({"sessionUpdate":"subagent_spawned","subagentSessionId":session,"name":"Build app","launchMode":"background"}),
        )
    };
    let tool = |session: &str, id: &str| {
        update(
            session,
            json!({"sessionUpdate":"tool_call","toolCallId":id,"name":"Bash","title":id,"status":"completed","kind":"execute",
                "_meta":{"claudeCode":{"parentToolUseId":"launch"}}}),
        )
    };
    let frames = [
        spawned("child"),
        tool("child", "first-run"),
        update(
            "root",
            json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"child","state":"completed"}),
        ),
        spawned("child:generation:2"),
        tool("child:generation:2", "second-run"),
    ];
    let mut live = ConversationReducer::new(CredentialRedactor::none());
    live.state.supports_native_subagent_launch_mode = true;
    for (index, frame) in frames.into_iter().enumerate() {
        live.apply_record(&WireRecord {
            seq: index as u64 + 1,
            ts_ms: 1000 * (index as u64 + 1),
            dir: Direction::FromAgent,
            line: frame.to_string(),
            invalid: None,
        });
    }
    // The app rebuilds its cards from these items after a restart.
    let encoded = serde_json::to_vec(&live.snapshot()).unwrap();
    let restored =
        ConversationReducer::from_snapshot(serde_json::from_slice(&encoded).unwrap(), CredentialRedactor::none())
            .unwrap();
    for reducer in [&live, &restored] {
        for (session, status, call) in [
            ("child", CoordinatorChatAgentStatus::Completed, "first-run"),
            ("child:generation:2", CoordinatorChatAgentStatus::Running, "second-run"),
        ] {
            let idx = reducer.agent_index(session).unwrap();
            let CoordinatorChatItemKind::Agent(agent) = &reducer.items()[idx].kind else {
                panic!()
            };
            assert_eq!(agent.launch_mode, CoordinatorChatAgentLaunchMode::Background);
            assert_eq!(agent.status, status);
            let calls: Vec<_> = reducer
                .items()
                .iter()
                .filter_map(|item| match &item.kind {
                    CoordinatorChatItemKind::ToolCall(tool) if tool.agent_session_id.as_deref() == Some(session) => {
                        Some(tool.tool_call_id.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(calls, [call]);
        }
    }
}

#[test]
fn native_launch_capability_is_read_from_initialize_and_defaults_to_false() {
    for capabilities in [json!([]), json!(["nativeSubagentLaunchMode"])] {
        let mut reducer = ConversationReducer::new(CredentialRedactor::none());
        let messages = [
            (
                Direction::ToAgent,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
            ),
            (
                Direction::FromAgent,
                json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"_meta":{"jetbrains":{"air":{"capabilities":capabilities}}}}}),
            ),
        ];
        for (index, (dir, message)) in messages.into_iter().enumerate() {
            reducer.apply_record(&WireRecord {
                seq: index as u64 + 1,
                ts_ms: 1000,
                dir,
                line: message.to_string(),
                invalid: None,
            });
        }
        assert_eq!(
            reducer.state.supports_native_subagent_launch_mode,
            capabilities.as_array().unwrap().len() == 1
        );
    }
}

#[test]
fn recorded_adapter_lifecycle_retains_running_state_and_final_sdk_duration() {
    // Captured from the bundled adapter contract_test, including terminal
    // task_updated followed by the later task_notification usage duration.
    for line in include_str!("../../../testdata/native_agent_lifecycle.jsonl").lines() {
        let recording: Value = serde_json::from_str(line).unwrap();
        let events = recording["events"].as_array().unwrap();
        let mut reducer = ConversationReducer::new(CredentialRedactor::none());
        for record in &records("completed")[..3] {
            reducer.apply_record(record);
        }
        let mut captured = Vec::new();
        for (index, params) in events.iter().enumerate() {
            let record = WireRecord {
                seq: 4 + index as u64,
                ts_ms: 10_000 + 10_000 * index as u64,
                dir: Direction::FromAgent,
                line: json!({"jsonrpc":"2.0", "method":"session/update", "params":params}).to_string(),
                invalid: None,
            };
            reducer.apply_record(&record);
            captured.push(record);
            let item = &reducer.items()[reducer.agent_index("child").unwrap()];
            let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                panic!()
            };
            assert_eq!(item.ts_ms, 10_000, "launch time remains stable");
            if index < 2 {
                assert_eq!(agent.status, CoordinatorChatAgentStatus::Running);
                assert_eq!(agent.ended_ts_ms, None, "async launch result is not completion");
                assert_eq!(agent.duration_ms, None);
            } else {
                assert_eq!(
                    agent.status,
                    match recording["status"].as_str().unwrap() {
                        "completed" => CoordinatorChatAgentStatus::Completed,
                        "failed" => CoordinatorChatAgentStatus::Failed,
                        "stopped" => CoordinatorChatAgentStatus::Stopped,
                        _ => panic!(),
                    }
                );
                assert_eq!(agent.ended_ts_ms, Some(30_000), "usage does not move completion time");
                assert_eq!(agent.duration_ms, (index == 3).then_some(12_345));
            }
        }
        for split in 0..=captured.len() {
            let mut prefix = ConversationReducer::new(CredentialRedactor::none());
            for record in records("completed")[..3].iter().chain(&captured[..split]) {
                prefix.apply_record(record);
            }
            let mut restored =
                ConversationReducer::from_snapshot(prefix.snapshot(), CredentialRedactor::none()).unwrap();
            for record in &captured[split..] {
                restored.apply_record(record);
            }
            assert_eq!(restored.items(), reducer.items());
        }
    }
}

#[test]
fn legacy_lifecycle_diagnostic_only_identifies_new_unresolved_root_launches() {
    for input in [
        json!({}),
        json!({"run_in_background":false}),
        json!({"run_in_background":true}),
        json!(null),
        json!("broken"),
        json!({"run_in_background":"true"}),
    ] {
        for native in [false, true] {
            let mut reducer = ConversationReducer::new(CredentialRedactor::default());
            if native {
                for record in records("completed") {
                    reducer.apply_record(&record);
                }
            }
            let seq = 100;
            let record = WireRecord {
                seq, ts_ms: 1000, dir: Direction::FromAgent, invalid: None,
                line: update("root", json!({"sessionUpdate":"tool_call", "toolCallId":"legacy", "name":"Agent", "title":"Launch", "rawInput":input})).to_string(),
            };
            let delta = reducer.apply_record(&record);
            let expected = !native && input != json!({"run_in_background":false});
            assert_eq!(
                reducer.unresolved_legacy_agent_call(seq, &delta),
                expected.then_some("legacy")
            );
            let duplicate = WireRecord { seq: 101, ..record };
            let delta = reducer.apply_record(&duplicate);
            assert_eq!(reducer.unresolved_legacy_agent_call(101, &delta), None);
        }
    }
}
