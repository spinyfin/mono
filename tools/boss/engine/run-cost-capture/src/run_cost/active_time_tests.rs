use super::*;
use serde_json::json;

fn capture(text: &str) -> CostAccumulator {
    let mut accumulator = CostAccumulator::default();
    for line in text.lines() {
        accumulator.ingest(Path::new("timing.jsonl"), &serde_json::from_str(line).unwrap(), false);
    }
    accumulator
}

// Captured from Claude Code 2.1.336 with the worker model/effort/permission
// flags, in print mode against the existing Anthropic SSE loopback fixture.
// Print mode emits no system/turn_duration, even after successful exit.
#[test]
fn current_claude_print_turn_uses_emitted_prompt_and_terminal_reply() {
    let accumulator = capture(include_str!("testdata/claude_2_1_336_timing.jsonl"));
    assert_eq!(accumulator.snapshot().unwrap().agent_active_ms, Some(33));
    assert!(!accumulator.active_time.has_open_turn());
}

#[test]
fn current_claude_tui_native_and_interrupted_turns_capture_time() {
    // Same installed CLI and loopback model, now in the worker's TUI mode.
    // Normal completion writes turn_duration; Escape during a tool call
    // writes a harness interruption message without that native timing row.
    for (fixture, duration) in [
        (include_str!("testdata/claude_2_1_336_tui.jsonl"), 77),
        (include_str!("testdata/claude_2_1_336_aborted.jsonl"), 1757),
    ] {
        let accumulator = capture(fixture);
        assert_eq!(accumulator.snapshot().unwrap().agent_active_ms, Some(duration));
        assert!(!accumulator.active_time.has_open_turn());
    }
}

// Real Codex CLI 0.169.0 TUI transcripts, with worker approval/effort
// settings (danger-full-access, gpt-6.2-sol) and an isolated auth snapshot.
// Escape during a tool call emits
// turn_aborted with duration_ms, not task_complete.
#[test]
fn current_codex_complete_and_interrupted_turns_both_capture_native_time() {
    for (fixture, duration) in [
        (include_str!("testdata/codex_0_169_complete.jsonl"), 3047),
        (include_str!("testdata/codex_0_169_aborted.jsonl"), 3073),
    ] {
        let accumulator = capture(fixture);
        assert_eq!(accumulator.snapshot().unwrap().agent_active_ms, Some(duration));
        assert!(!accumulator.active_time.has_open_turn());
    }
}

#[test]
fn native_duration_supersedes_claude_boundary_time_without_double_counting() {
    let mut accumulator = capture(include_str!("testdata/claude_2_1_336_timing.jsonl"));
    assert_eq!(
        accumulator.active_time.settlement(),
        TurnSettlement::AwaitingClaudeNative
    );
    let native = json!({"type":"system","subtype":"turn_duration","uuid":"duration","durationMs":54});
    for _ in 0..2 {
        accumulator.ingest(Path::new("timing.jsonl"), &native, false);
    }
    assert_eq!(accumulator.snapshot().unwrap().agent_active_ms, Some(54));
    assert_eq!(accumulator.active_time.settlement(), TurnSettlement::Settled);
}

#[test]
fn distinct_claude_turn_duration_records_after_one_user_prompt_accumulate_and_replay_idempotently() {
    let mut timing = active_time::ActiveTime::default();
    timing.ingest(&json!({
        "type": "user",
        "uuid": "prompt-1",
        "timestamp": "2026-12-04T10:00:00.000Z",
        "message": {"role": "user", "content": "start work"}
    }));
    timing.ingest(&json!({
        "type": "assistant",
        "timestamp": "2026-12-04T10:00:00.100Z",
        "message": {"id": "msg-1", "role": "assistant", "stop_reason": "end_turn"}
    }));
    assert_eq!(timing.total(), Some(100));
    assert_eq!(timing.settlement(), TurnSettlement::AwaitingClaudeNative);

    let first_native = json!({
        "type": "system",
        "subtype": "turn_duration",
        "uuid": "dur-1",
        "durationMs": 120,
        "timestamp": "2026-12-04T10:00:00.120Z"
    });
    let second_native = json!({
        "type": "system",
        "subtype": "turn_duration",
        "uuid": "dur-2",
        "durationMs": 350,
        "timestamp": "2026-12-04T10:00:05.000Z"
    });

    timing.ingest(&first_native);
    assert_eq!(timing.total(), Some(120));
    assert_eq!(timing.settlement(), TurnSettlement::Settled);

    timing.ingest(&second_native);
    assert_eq!(timing.total(), Some(470));

    // Replaying either or both records must stay idempotent.
    timing.ingest(&first_native);
    timing.ingest(&second_native);
    assert_eq!(timing.total(), Some(470));
}

#[test]
fn codex_boundary_fallback_excludes_idle_time_and_native_replay_can_fill_duration() {
    let mut timing = active_time::ActiveTime::default();
    for (kind, id, timestamp) in [
        ("task_started", "a", "2026-12-04T10:00:00.000Z"),
        ("turn_aborted", "a", "2026-12-04T10:00:01.250Z"),
        ("task_started", "b", "2026-12-04T12:00:00.000Z"),
        ("task_complete", "b", "2026-12-04T12:00:02.750Z"),
    ] {
        timing.ingest(&json!({"type":"event_msg","timestamp":timestamp,"payload":{"type":kind,"turn_id":id}}));
    }
    assert_eq!(timing.total(), Some(4000));
    for _ in 0..2 {
        timing.ingest(&json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"b","duration_ms":2800}}));
    }
    assert_eq!(timing.total(), Some(4050));
}

#[test]
fn missing_or_invalid_boundaries_are_unknown_not_execution_wall_time() {
    for (start, end) in [
        (None, Some("2026-12-04T10:00:01Z")),
        (Some("2026-12-04T10:00:02Z"), Some("2026-12-04T10:00:01Z")),
        (Some("2026-12-04T10:00:00Z"), None),
    ] {
        let mut timing = active_time::ActiveTime::default();
        timing.ingest(&json!({"type":"event_msg","timestamp":start,"payload":{"type":"task_started","turn_id":"a"}}));
        assert!(timing.has_open_turn());
        assert_eq!(timing.total(), None);
        timing.ingest(&json!({"type":"event_msg","timestamp":end,"payload":{"type":"turn_aborted","turn_id":"a"}}));
        assert_eq!(timing.total(), None);
    }
}

#[test]
fn an_old_truncated_turn_does_not_interrupt_a_later_completed_turn() {
    let mut timing = active_time::ActiveTime::default();
    timing.ingest(&json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"old"}}));
    timing.ingest(&json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"new"}}));
    assert!(timing.has_open_turn());
    timing.ingest(&json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"new","duration_ms":500}}));
    assert!(!timing.has_open_turn());
    assert_eq!(timing.total(), Some(500));
}

#[tokio::test]
async fn final_capture_after_interruption_reads_timing_without_another_hook() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollout.jsonl");
    let full = include_str!("testdata/codex_0_169_aborted.jsonl");
    let (prefix, _) = full.rsplit_once("{\"timestamp\"").unwrap();
    tokio::fs::write(&path, prefix).await.unwrap();
    let mut tail = RunCostTail::default();
    tail.poll(&path, None, false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    assert!(tail.tails[&path].accumulator.active_time.has_open_turn());
    assert_eq!(tail.snapshot().unwrap().agent_active_ms, None);
    tokio::fs::write(&path, full).await.unwrap();
    tail.poll(&path, None, false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    assert_eq!(tail.snapshot().unwrap().agent_active_ms, Some(3073));
    tail.poll(&path, None, false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    assert_eq!(tail.snapshot().unwrap().agent_active_ms, Some(3073));
}
