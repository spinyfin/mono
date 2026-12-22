use super::*;
use serde_json::json;

pub(super) fn record(seq: u64, dir: Direction, value: Value) -> WireRecord {
    WireRecord {
        seq,
        ts_ms: seq,
        dir,
        line: value.to_string(),
        invalid: None,
    }
}

pub(super) fn running() -> ConversationReducer {
    let mut reducer = ConversationReducer::new(CredentialRedactor::new("private-credential"));
    for (index, (dir, value)) in [
        (Direction::ToAgent, json!({"id":1,"method":"initialize","params":{}})),
        (Direction::FromAgent, json!({"id":1,"result":{"agentInfo":{"name":"codex-acp"},"protocolVersion":1}})),
        (Direction::ToAgent, json!({"id":2,"method":"session/new","params":{}})),
        (Direction::FromAgent, json!({"id":2,"result":{"sessionId":"session"}})),
        (Direction::ToAgent, json!({"id":3,"method":"session/prompt","params":{"sessionId":"session","prompt":[{"type":"text","text":"private prompt"}]}})),
        (Direction::FromAgent, json!({"method":"session/update","params":{"sessionId":"session","update":{"sessionUpdate":"session_info_update","_meta":{"codex":{"activeTurnId":"native"}}}}})),
    ].into_iter().enumerate() {
        reducer.apply_record(&record(index as u64 + 1, dir, value));
    }
    reducer
}

#[test]
fn retry_requires_original_unfinished_turn_and_no_journalled_cancel() {
    let mut reducer = running();
    let mut pending = PendingCancel::new(&reducer, Initiator::ClientStop);
    assert!(pending.may_retry(&reducer));
    let cancel = record(
        7,
        Direction::ToAgent,
        json!({"method":"session/cancel","params":{"sessionId":"session"}}),
    );
    pending.observe(&cancel);
    assert!(!pending.may_retry(&reducer));

    let pending = PendingCancel::new(&reducer, Initiator::EnginePrompt);
    reducer.apply_record(&record(
        8,
        Direction::FromAgent,
        json!({"id":3,"result":{"stopReason":"cancelled"}}),
    ));
    assert!(!pending.may_retry(&reducer));
}

#[test]
fn stale_completions_neither_finish_nor_retarget_the_active_turn() {
    let mut reducer = running();
    let pending = PendingCancel::new(&reducer, Initiator::ClientStop);
    let stale = record(
        7,
        Direction::FromAgent,
        json!({"id":99,"result":{"stopReason":"cancelled"}}),
    );
    assert!(!terminal_observation(&reducer, &stale).unwrap().matched_prompt);
    reducer.apply_record(&stale);
    assert!(pending.may_retry(&reducer));
    let stale_native = record(
        8,
        Direction::FromAgent,
        json!({
            "method":"session/update","params":{"sessionId":"session",
            "update":{"sessionUpdate":"session_info_update","_meta":{"codex":{"completedTurnId":"old","completedTurnStatus":"interrupted"}}}}
        }),
    );
    assert!(!terminal_observation(&reducer, &stale_native).unwrap().matched_prompt);
    reducer.apply_record(&stale_native);
    assert_eq!(reducer.native_turn_id(), Some("native"));
    assert!(pending.may_retry(&reducer));
}

#[test]
fn terminal_observations_distinguish_cancellation_from_failure_without_content() {
    let reducer = running();
    let cancelled = record(
        7,
        Direction::FromAgent,
        json!({"id":3,"result":{"stopReason":"cancelled","secret":"private prompt"}}),
    );
    let observed = terminal_observation(&reducer, &cancelled).unwrap();
    assert!(observed.matched_prompt);
    assert_eq!(observed.kind, "cancelled");
    assert!(
        !reducer.state().cancel_requested,
        "driver cancellation is not evidence of Stop"
    );
    let failure = record(
        8,
        Direction::FromAgent,
        json!({"id":3,"error":{"code":-32000,"message":"private prompt"}}),
    );
    let observed = terminal_observation(&reducer, &failure).unwrap();
    assert_eq!(observed.kind, "failed");
    assert_eq!(observed.error_code, Some(-32000));
    assert_eq!(
        safe_id("private-credential", &CredentialRedactor::new("private-credential")),
        "redacted"
    );
    assert_eq!(
        safe_id("private prompt", &CredentialRedactor::new("credential")),
        "redacted"
    );
    assert_eq!(terminal_kind("private prompt"), "unknown");
}

#[test]
fn adapter_signals_are_optional_facts_and_ignore_arbitrary_metadata() {
    let reducer = running();
    let response = record(
        7,
        Direction::FromAgent,
        json!({
            "id":3, "result":{"stopReason":"cancelled", "_meta":{"bossCancellation":{
                "turnId":"native", "clientCancelRequested":false, "requestAborted":false,
                "sessionClosing":false, "prompt":"private prompt", "secret":"private-credential"
            }}}
        }),
    );
    let observed = terminal_observation(&reducer, &response).unwrap();
    assert_eq!(observed.turn_id.as_deref(), Some("native"));
    assert_eq!(observed.signals.client_cancel, Some(false));
    assert_eq!(observed.signals.request_aborted, Some(false));
    assert_eq!(observed.signals.session_closing, Some(false));
    let legacy = record(
        8,
        Direction::FromAgent,
        json!({"id":3,"result":{"stopReason":"cancelled"}}),
    );
    assert_eq!(
        terminal_observation(&reducer, &legacy).unwrap().signals.client_cancel,
        None
    );
    let invalid = record(
        9,
        Direction::FromAgent,
        json!({
            "id":3,"result":{"stopReason":"cancelled","_meta":{"bossCancellation":{"clientCancelRequested":"private prompt"}}}
        }),
    );
    assert_eq!(
        terminal_observation(&reducer, &invalid).unwrap().signals.client_cancel,
        None
    );
}
