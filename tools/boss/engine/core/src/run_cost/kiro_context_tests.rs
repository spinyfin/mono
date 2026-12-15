use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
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

#[tokio::test]
async fn kiro_context_reaches_usage_rows_and_survives_restart_and_compaction() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Kiro context measurement");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "kiro", "amazon-ergo", None)
        .unwrap();
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "workspace", "/tmp/ws")
        .unwrap();
    let session = dir.path().join("sessions/ws/kiro-context");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(
        session.join("session.json"),
        r#"{"sessionId":"kiro-context","modelId":"amazon-ergo"}"#,
    )
    .unwrap();
    let transcript = session.join("messages.jsonl");
    let initial = format!(
        "{}\n{}\n{}",
        meter("first", json!(2)),
        meter("peak", json!(22)),
        include_str!("testdata/kiro_native.jsonl")
    );
    std::fs::write(&transcript, &initial).unwrap();
    let capture = RunCostCapture::new();
    for restart in [false, true] {
        if restart {
            capture.forget(&execution.id);
        }
        capture
            .capture_and_persist(&db, &execution.id, &transcript, Some(dir.path()))
            .await
            .unwrap();
        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        let run = &records.runs[0];
        assert_eq!(run.first_call_context_tokens, Some(20_000));
        assert_eq!(run.peak_context_tokens, Some(220_000));
        assert_eq!(run.compactions, Some(0));
        assert_eq!(run.input_tokens, None);
    }
    let compact = json!({"id":"compact","payload":{"type":"tombstone","kind":"summarization"}});
    std::fs::write(
        &transcript,
        format!("{initial}{compact}\n{}\n", meter("after", json!(3))),
    )
    .unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &transcript, Some(dir.path()))
        .await
        .unwrap();
    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let run = &records.runs[0];
    assert_eq!(run.first_call_context_tokens, Some(20_000));
    assert_eq!(run.peak_context_tokens, Some(220_000));
    assert_eq!(run.compactions, Some(1));
}
