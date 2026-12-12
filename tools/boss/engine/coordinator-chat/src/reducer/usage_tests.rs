use boss_agent_host::journal::{Direction, WireRecord};
use boss_protocol::{CoordinatorChatContextLimitKind, CoordinatorChatItemKind};
use serde_json::{Value, json};

use super::ConversationReducer;
use crate::redact::CredentialRedactor;

fn wire(seq: u64, dir: Direction, payload: Value) -> WireRecord {
    WireRecord {
        seq,
        ts_ms: 1_795_000_000_000 + seq,
        dir,
        line: payload.to_string(),
        invalid: None,
    }
}

fn init_records(capabilities: &[&str]) -> [WireRecord; 2] {
    [
        wire(
            1,
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        ),
        wire(
            2,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": {"name": "@agentclientprotocol/claude-agent-acp", "version": "0.110.0-boss.2"},
                    "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": capabilities}}},
                }
            }),
        ),
    ]
}

#[test]
fn patched_adapter_maps_auto_compact_and_context_window_and_unreported_limits() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    for rec in init_records(&["nativeSubagentSessions", "sessionContextLimit"]) {
        reducer.apply_record(&rec);
    }
    assert!(reducer.state().supports_session_context_limit);

    // 1. Before runtime reports a limit: size is 0 and limit_kind is None.
    reducer.apply_record(&wire(
        3,
        Direction::FromAgent,
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 22_658,
                    "size": 0,
                    "_meta": {"_claude/model": "claude-opus-4-6"}
                }
            }
        }),
    ));
    let u0 = reducer.state().usage.as_ref().expect("usage recorded");
    assert_eq!(u0.used, 22_658);
    assert_eq!(u0.size, 0);
    assert_eq!(u0.limit_kind, None);

    // 2. Raw window fallback (e.g. auto-compaction disabled or result before getContextUsage):
    reducer.apply_record(&wire(
        4,
        Direction::FromAgent,
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 161_000,
                    "size": 1_000_000,
                    "_meta": {
                        "_claude/model": "claude-opus-4-6",
                        "_claude/contextLimit": {"kind": "context_window"}
                    }
                }
            }
        }),
    ));
    let u1 = reducer.state().usage.as_ref().expect("usage recorded");
    assert_eq!(u1.size, 1_000_000);
    assert_eq!(u1.limit_kind, Some(CoordinatorChatContextLimitKind::ContextWindow));

    // 3. Auto-compaction threshold reported by getContextUsage:
    reducer.apply_record(&wire(
        5,
        Direction::FromAgent,
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 161_000,
                    "size": 367_000,
                    "cost": {"amount": 0.14, "currency": "USD"},
                    "_meta": {
                        "_claude/model": "claude-opus-4-6",
                        "_claude/contextLimit": {"kind": "auto_compact", "window": 400_000}
                    }
                }
            }
        }),
    ));
    let u2 = reducer.state().usage.as_ref().expect("usage recorded");
    assert_eq!(u2.used, 161_000);
    assert_eq!(u2.size, 367_000);
    assert_eq!(u2.limit_kind, Some(CoordinatorChatContextLimitKind::AutoCompact));
    assert_eq!(u2.cost_amount, Some(0.14));

    let last_usage_item = reducer
        .items()
        .iter()
        .rev()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("usage item emitted");
    assert_eq!(
        last_usage_item.limit_kind,
        Some(CoordinatorChatContextLimitKind::AutoCompact)
    );
}

#[test]
fn stock_adapter_without_capability_keeps_limit_kind_none() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    for rec in init_records(&["nativeSubagentSessions"]) {
        reducer.apply_record(&rec);
    }
    assert!(!reducer.state().supports_session_context_limit);

    reducer.apply_record(&wire(
        3,
        Direction::FromAgent,
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 183_000,
                    "size": 1_000_000,
                    "_meta": {
                        "_claude/model": "claude-opus-4-6",
                        "_claude/contextLimit": {"kind": "auto_compact"}
                    }
                }
            }
        }),
    ));
    let usage = reducer.state().usage.as_ref().expect("usage recorded");
    assert_eq!(usage.size, 1_000_000);
    assert_eq!(usage.limit_kind, None);
}

#[test]
fn result_without_context_does_not_replace_last_reading() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    for (seq, used, known) in [(1, 120, true), (2, 0, false)] {
        reducer.apply_record(&wire(
            seq,
            Direction::FromAgent,
            json!({
                "jsonrpc":"2.0", "method":"session/update", "params":{
                    "sessionId":"s", "update":{"sessionUpdate":"usage_update",
                    "used":used, "size":1000,
                    "_meta":{"dev.spinyfin.boss/contextKnown":known}}
                }
            }),
        ));
    }
    assert_eq!(reducer.state.usage.as_ref().unwrap().used, 120);
    assert_eq!(reducer.items.items.len(), 1);
}
