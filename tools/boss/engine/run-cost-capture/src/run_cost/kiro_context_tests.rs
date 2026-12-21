use super::*;
use serde_json::json;

fn meter(id: &str, percentage: Value) -> Value {
    json!({"id": id, "payload": {"type": "session_metadata", "key": "contextUsage",
        "executionId": "turn", "value": {"usagePercentage": percentage}}})
}

#[test]
fn captured_cli_context_and_manual_compaction_keep_estimates_out_of_the_peak() {
    let mut shape = kiro_context::KiroContext::default();
    shape.observe_session(&json!({"modelId":"amazon-ergo"}));
    for line in include_str!("testdata/kiro_context.jsonl").lines() {
        shape.observe(&serde_json::from_str(line).unwrap());
    }
    let figures = shape.figures().unwrap();
    assert_eq!(figures.first_call_context_tokens, Some(4_974));
    assert_eq!(figures.peak_context_tokens, Some(4_974));
    assert_eq!(figures.compactions, Some(1));
}

#[test]
fn kiro_replays_compactions_without_moving_first_call_or_lowering_peak() {
    let mut shape = kiro_context::KiroContext::default();
    let records = [
        meter("first", json!(3.125)),
        meter("peak", json!(21.5)),
        json!({"id":"compact", "payload":{"type":"tombstone","kind":"summarization"}}),
        json!({"id":"summary", "payload":{"type":"assistant","operationType":"Summary"}}),
        json!({"id":"estimate", "payload":{"type":"session_metadata","key":"contextUsage",
            "value":{"usagePercentage":90,"estimated":true}}}),
        meter("after", json!(4)),
    ];
    for raw in records.iter().chain(records.iter()) {
        shape.observe(raw);
    }
    assert_eq!(shape.figures().unwrap().peak_context_tokens, None);
    shape.observe_session(&json!({"modelId":"amazon-ergo"}));
    let figures = shape.figures().unwrap();
    assert_eq!(figures.first_call_context_tokens, Some(31_250));
    assert_eq!(figures.peak_context_tokens, Some(215_000));
    assert_eq!(figures.first_call_cache_write_tokens, None);
    assert_eq!(figures.compactions, Some(1));
    let mut child = meter("child", json!(99));
    child["payload"]["subExecutionId"] = json!("child");
    shape.observe(&child);
    assert_eq!(shape.figures().unwrap().peak_context_tokens, Some(215_000));
    shape.observe(&meter("malformed", json!("unknown")));
    assert_eq!(shape.figures().unwrap().peak_context_tokens, None);
    assert_eq!(shape.figures().unwrap().first_call_context_tokens, Some(31_250));
}

#[test]
fn kiro_unknown_model_or_route_never_uses_a_guessed_window() {
    let mut shape = kiro_context::KiroContext::default();
    shape.observe(&meter("first", json!(20)));
    shape.observe_session(&json!({"modelId":"unknown"}));
    assert_eq!(shape.figures().unwrap().peak_context_tokens, None);
    shape.observe_session(&json!({"modelId":"claude-sonnet-5.5"}));
    assert_eq!(shape.figures().unwrap().peak_context_tokens, Some(200_000));
    shape.observe(&json!({"payload":{"type":"model_route","toModel":"unknown"}}));
    assert_eq!(shape.figures().unwrap().peak_context_tokens, None);
}

#[test]
fn kiro_does_not_relabel_an_unreadable_first_meter_or_another_dialect() {
    let mut shape = kiro_context::KiroContext::default();
    shape.observe(&json!({"type":"event_msg","payload":{"type":"turn_start"}}));
    assert!(shape.figures().is_none());
    shape.observe_session(&json!({"modelId":"amazon-ergo"}));
    shape.observe(&meter("first", Value::Null));
    shape.observe(&meter("later", json!(20)));
    let figures = shape.figures().unwrap();
    assert_eq!(figures.first_call_context_tokens, None);
    assert_eq!(figures.peak_context_tokens, None);
}
