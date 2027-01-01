use super::{progress::OpencodeProgress, transcript::OpencodeTranscriptSession};
use crate::{ProgressSessionConfig, ProgressSessionNormalizer, TranscriptSessionNormalizer};
use boss_acp_client::journal::{Direction, WireRecord};
use boss_protocol::WorkerEvent;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn record(dir: Direction, frame: Value) -> Value {
    serde_json::to_value(WireRecord {
        seq: 1,
        ts_ms: 1000,
        dir,
        line: frame.to_string(),
        invalid: None,
    })
    .unwrap()
}

fn start(progress: &mut OpencodeProgress) {
    progress
        .normalize_progress_events(&record(Direction::ToAgent, json!({"id": 1, "method": "session/new"})))
        .unwrap();
    progress
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({"id": 1, "result": {"sessionId": "root"}}),
        ))
        .unwrap();
    progress
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 2, "method": "session/prompt", "params": {"sessionId": "root"}}),
        ))
        .unwrap();
}

fn update(session: &str, update: Value) -> Value {
    record(
        Direction::FromAgent,
        json!({"method": "session/update", "params": {"sessionId": session, "update": update}}),
    )
}

#[test]
fn thousands_of_chunks_keep_text_and_one_heartbeat_per_second() {
    for batching in [false, true] {
        let mut progress = OpencodeProgress::new(&ProgressSessionConfig::default());
        start(&mut progress);
        let mut transcript = OpencodeTranscriptSession::default();
        let now = Instant::now();
        let mut count = 0;
        let mut expected = String::new();
        let mut final_entry = Value::Null;
        for i in 0..5000 {
            let text = format!("piece {i} λ\n");
            expected.push_str(&text);
            let raw = update(
                "root",
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
            );
            let events = progress
                .normalize_at(&raw, now + Duration::from_millis(i), batching)
                .unwrap();
            assert!(
                events
                    .iter()
                    .all(|event| matches!(event, WorkerEvent::ModelProgress { .. }))
            );
            count += events.len();
            final_entry = transcript.normalize_transcript_entry(raw);
        }
        assert_eq!(count, if batching { 5 } else { 5000 });
        assert_eq!(final_entry["content"][0]["text"], expected);
        eprintln!(
            "batching={batching}: 5000 chunks over 5 simulated seconds -> {count} progress events; full text preserved"
        );
    }
}

#[test]
fn tools_errors_and_turn_end_bypass_text_throttling_in_order() {
    let mut progress = OpencodeProgress::new(&ProgressSessionConfig::default());
    start(&mut progress);
    let now = Instant::now();
    let text = update(
        "root",
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"text": "thinking"}}),
    );
    assert_eq!(progress.normalize_at(&text, now, true).unwrap().len(), 1);
    assert!(
        progress
            .normalize_at(&text, now + Duration::from_millis(999), true)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        progress
            .normalize_at(&text, now + Duration::from_secs(1), true)
            .unwrap()
            .len(),
        1
    );
    let now = now + Duration::from_secs(1);
    let child = update(
        "child",
        json!({"sessionUpdate": "agent_message_chunk", "content": {"text": "child"}}),
    );
    assert_eq!(progress.normalize_at(&child, now, true).unwrap().len(), 1);
    let tool = update(
        "root",
        json!({"sessionUpdate": "tool_call", "toolCallId": "call", "title": "bash", "rawInput": {"command": "pwd"}}),
    );
    assert!(matches!(
        progress.normalize_at(&tool, now, true).unwrap()[0],
        WorkerEvent::PreToolUse { .. }
    ));
    let result = update(
        "root",
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call", "status": "completed", "rawOutput": {"output": "done"}}),
    );
    assert!(matches!(
        progress.normalize_at(&result, now, true).unwrap()[0],
        WorkerEvent::PostToolUse { .. }
    ));
    let failure = record(Direction::FromAgent, json!({"id": 2, "error": {"message": "failed"}}));
    let events = progress.normalize_at(&failure, now, true).unwrap();
    assert!(matches!(
        events.as_slice(),
        [WorkerEvent::Notification { .. }, WorkerEvent::Stop { .. }]
    ));
    // Runtime disable takes effect for an existing session immediately.
    assert_eq!(progress.normalize_at(&text, now, false).unwrap().len(), 1);
}


#[test]
fn scoped_batching_switches_are_isolated_and_restore_nested_values() {
    let _outer = crate::test_support::opencode_text_progress_batching_override(true);
    let other = std::thread::spawn(|| {
        let _scope = crate::test_support::opencode_text_progress_batching_override(true);
        super::set_text_progress_batching_enabled(false);
        assert!(!super::text_progress_batching_enabled());
    });
    other.join().unwrap();
    assert!(super::text_progress_batching_enabled());
    {
        let _inner = crate::test_support::opencode_text_progress_batching_override(false);
        assert!(!super::text_progress_batching_enabled());
        super::set_text_progress_batching_enabled(true);
        assert!(super::text_progress_batching_enabled());
        super::set_text_progress_batching_enabled(false);
    }
    assert!(super::text_progress_batching_enabled());
}

#[test]
fn live_batching_override_is_isolated_and_restored() {
    let _enabled = crate::test_support::opencode_text_progress_batching_override(true);
    assert!(super::text_progress_batching_enabled());
    {
        let _disabled = crate::test_support::opencode_text_progress_batching_override(false);
        std::thread::spawn(|| {
            let _other = crate::test_support::opencode_text_progress_batching_override(true);
            super::set_text_progress_batching_enabled(false);
            assert!(!super::text_progress_batching_enabled());
            super::set_text_progress_batching_enabled(true);
            assert!(super::text_progress_batching_enabled());
        })
        .join()
        .unwrap();
        assert!(!super::text_progress_batching_enabled());
        super::set_text_progress_batching_enabled(true);
        assert!(super::text_progress_batching_enabled());
        super::set_text_progress_batching_enabled(false);
    }
    assert!(super::text_progress_batching_enabled());
}

