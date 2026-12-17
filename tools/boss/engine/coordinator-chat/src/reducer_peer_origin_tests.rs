use boss_agent_host::journal::{Direction, WireRecord};
use boss_protocol::{CoordinatorChatItemKind, CoordinatorChatTurnOrigin};
use serde_json::json;

use super::{TEST_SECRET, record};
use crate::redact::{CredentialRedactor, REDACTED_PLACEHOLDER};
use crate::reducer::ConversationReducer;

#[test]
fn peer_origin_and_thought_chunks_and_invalid_records_are_handled() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::new(TEST_SECRET));
    let records = [
        record(
            1,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s",
                    "update": {
                        "sessionUpdate": "async_task_spawned",
                        "asyncTaskId": "autonomous-turn-peer",
                        "taskType": "turn",
                        "name": "Claude is working"
                    }
                }
            }),
        ),
        record(
            2,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s",
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": format!("thinking with {TEST_SECRET}")}
                    }
                }
            }),
        ),
        WireRecord {
            seq: 3,
            ts_ms: 1_795_000_000_003,
            dir: Direction::FromAgent,
            line: "invalid preview".to_owned(),
            invalid: Some("invalid_utf8".to_owned()),
        },
        record(
            4,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s",
                    "update": {
                        "sessionUpdate": "async_task_state_update",
                        "asyncTaskId": "autonomous-turn-peer",
                        "state": "completed"
                    }
                }
            }),
        ),
        record(
            5,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1234,
                        "size": 1000000,
                        "_meta": {
                            "_claude/origin": {
                                "kind": "peer",
                                "name": "other-session",
                                "verifiedLocal": true,
                                "body": "ping"
                            }
                        }
                    }
                }
            }),
        ),
    ];

    for rec in &records {
        reducer.apply_record(rec);
    }

    let thought = reducer
        .items()
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::Thought(thought) => Some(thought),
            _ => None,
        })
        .expect("thought item must be flushed");
    assert_eq!(thought.text, format!("thinking with {REDACTED_PLACEHOLDER}"));

    let boundary = reducer
        .items()
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::TurnBoundary(boundary) => Some(boundary),
            _ => None,
        })
        .expect("turn boundary must exist");
    assert!(boundary.agent_initiated);
    assert_eq!(boundary.origin, Some(CoordinatorChatTurnOrigin::Peer));
    let detail: serde_json::Value = serde_json::from_str(boundary.origin_detail.as_deref().unwrap()).unwrap();
    assert_eq!(detail["name"], "other-session");
    assert_eq!(detail["body"], "ping");
}
