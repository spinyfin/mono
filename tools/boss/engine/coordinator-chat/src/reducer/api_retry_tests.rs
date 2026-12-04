use super::*;
use serde_json::json;

fn apply(reducer: &mut ConversationReducer, dir: Direction, payload: Value) -> ReduceDelta {
    reducer.apply_record(&WireRecord {
        seq: reducer.last_wire_seq() + 1,
        ts_ms: 1000,
        dir,
        line: payload.to_string(),
        invalid: None,
    })
}

fn retry(reducer: &mut ConversationReducer, attempt: u64) -> ReduceDelta {
    apply(
        reducer,
        Direction::FromAgent,
        json!({
            "jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "root", "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "fallback secret"},
                    "_meta": {"dev.spinyfin.boss/apiRetry": {
                        "attempt": attempt, "maxRetries": 10, "retryDelayMs": 534,
                        "message": "Connection dropped: secret", "retrying": true
                    }}
                }
            }
        }),
    )
}

fn open_turn(reducer: &mut ConversationReducer) {
    apply(
        reducer,
        Direction::ToAgent,
        json!({
            "jsonrpc": "2.0", "id": 130, "method": "session/prompt",
            "params": {"sessionId": "root", "prompt": [{"type": "text", "text": "hello"}]}
        }),
    );
}

#[test]
fn retries_are_transient_redacted_replayable_and_clear_on_progress() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::new("secret"));
    open_turn(&mut reducer);
    let delta = retry(&mut reducer, 1);
    assert!(delta.state_changed);
    assert!(delta.message_delta.is_none());
    assert!(reducer.items().is_empty());
    assert!(reducer.in_progress_message().is_none());
    let status = reducer.state().api_retry.as_ref().unwrap();
    assert_eq!(status.message, "Connection dropped: [redacted]");
    assert_eq!(
        (status.attempt, status.max_retries, status.retry_delay_ms),
        (1, 10, 534)
    );
    retry(&mut reducer, 3);
    assert_eq!(reducer.state().api_retry.as_ref().unwrap().attempt, 3);
    let encoded = serde_json::to_value(reducer.snapshot()).unwrap();
    assert_eq!(encoded["state"]["api_retry"]["attempt"], 3);

    reducer = ConversationReducer::from_snapshot(
        serde_json::from_value(encoded).unwrap(),
        CredentialRedactor::new("secret"),
    )
    .unwrap();
    assert_eq!(reducer.state().api_retry.as_ref().unwrap().attempt, 3);

    for update in [
        json!({"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"Recovered"}}),
        json!({"sessionUpdate":"agent_thought_chunk", "content":{"type":"text","text":"Thinking"}}),
        json!({"sessionUpdate":"tool_call", "toolCallId":"tool", "title":"Read", "status":"pending"}),
    ] {
        retry(&mut reducer, 4);
        apply(
            &mut reducer,
            Direction::FromAgent,
            json!({
                "jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"root", "update":update}
            }),
        );
        assert!(reducer.state().api_retry.is_none());
    }
}

#[test]
fn legacy_child_tool_activity_does_not_clear_the_coordinators_retry() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    open_turn(&mut reducer);
    retry(&mut reducer, 3);
    for kind in ["tool_call", "tool_call_update"] {
        apply(
            &mut reducer,
            Direction::FromAgent,
            json!({
                "jsonrpc":"2.0", "method":"session/update", "params":{
                    "sessionId":"root", "update":{
                        "sessionUpdate":kind, "toolCallId":"child-tool", "title":"Read",
                        "status":"completed", "_meta":{"claudeCode":{"parentToolUseId":"launch"}}
                    }
                }
            }),
        );
        assert_eq!(reducer.state().api_retry.as_ref().unwrap().attempt, 3);
    }
}

#[test]
fn completion_cancel_and_rpc_failure_clear_retry_but_preserve_terminal_error() {
    for response in [
        json!({"result":{"stopReason":"end_turn"}}),
        json!({"result":{"stopReason":"cancelled"}}),
        json!({"error":{"code":-32603,"message":"Retries exhausted: secret"}}),
    ] {
        let mut reducer = ConversationReducer::new(CredentialRedactor::new("secret"));
        open_turn(&mut reducer);
        retry(&mut reducer, 10);
        let mut message = response.clone();
        message["jsonrpc"] = json!("2.0");
        message["id"] = json!(130);
        apply(&mut reducer, Direction::FromAgent, message);
        assert!(reducer.state().api_retry.is_none());
        if response.get("error").is_some() {
            assert!(reducer.items().iter().any(|item| matches!(&item.kind,
                CoordinatorChatItemKind::Notice(notice)
                if notice.notice_kind == CoordinatorChatNoticeKind::Error
                    && notice.text.contains("Retries exhausted: [redacted]")
            )));
        }
        retry(&mut reducer, 11);
        if matches!(reducer.state().phase, CoordinatorChatConnectionPhase::Failed { .. }) {
            assert!(reducer.state().api_retry.is_none());
        } else {
            assert_eq!(reducer.state().api_retry.as_ref().unwrap().attempt, 11);
        }
        assert!(!reducer.has_active_turn(), "session status must not reopen a turn");
    }
}

#[test]
fn terminal_api_error_is_a_transcript_error_not_assistant_text() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    open_turn(&mut reducer);
    retry(&mut reducer, 10);
    apply(
        &mut reducer,
        Direction::FromAgent,
        json!({
            "jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"root", "update":{
                "sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"Failed"},
                "_meta":{"dev.spinyfin.boss/apiRetry":{"retrying":false,"message":"Retries exhausted"}}
            }}
        }),
    );
    assert!(reducer.state().api_retry.is_none());
    assert!(
        matches!(&reducer.items()[0].kind, CoordinatorChatItemKind::Notice(notice)
        if notice.notice_kind == CoordinatorChatNoticeKind::Error && notice.text == "Retries exhausted")
    );
}

#[test]
fn autonomous_retry_is_session_status_until_first_progress() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    let delta = retry(&mut reducer, 1);
    assert!(delta.state_changed);
    assert!(!reducer.has_active_turn());
    assert!(reducer.items().is_empty());
    retry(&mut reducer, 2);
    assert_eq!(reducer.state().api_retry.as_ref().unwrap().attempt, 2);
    apply(
        &mut reducer,
        Direction::FromAgent,
        json!({
            "jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"root", "update":{
                "sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"Recovered"}
            }}
        }),
    );
    assert!(reducer.state().api_retry.is_none());
}
