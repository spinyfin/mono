use super::*;
use boss_cost_report::{self as cost_report, CostRunRecord};
use serde_json::json;

const GROK: &str = include_str!("testdata/grok_turns.jsonl");
const AGY: &str = include_str!("testdata/agy_planner.jsonl");

fn bedrock_step(session: &str, part: &str) -> Value {
    json!({"session_id":session, "message_id":"message", "part_id":part,
        "model":"global.amazon.ergo-1.0", "input_tokens":11,
        "cache_write_tokens":17, "cache_read_tokens":13, "output_tokens":7,
        "is_subagent":session != "root", "is_compaction":part == "compact",
        "finish_reason":"stop"})
}

#[test]
fn bedrock_step_identity_covers_root_recursive_children_and_compaction() {
    let mut usage = native::NativeUsage::default();
    let path = Path::new("/retained/usage.jsonl");
    let rows = [
        bedrock_step("root", "first"),
        bedrock_step("child", "first"),
        bedrock_step("grandchild", "first"),
        bedrock_step("root", "compact"),
    ];
    for row in rows.iter().chain(rows.iter()) {
        usage.ingest(path, row);
    }
    let snapshot = usage.snapshot().unwrap();
    assert_eq!(snapshot.input_tokens, Some(44));
    assert_eq!(snapshot.cache_creation_tokens, Some(68));
    assert_eq!(snapshot.cache_read_tokens, Some(52));
    assert_eq!(snapshot.output_tokens, Some(28));
    assert_eq!(snapshot.rounds, Some(4));
    assert_eq!(snapshot.model.as_deref(), Some("global.amazon.ergo-1.0"));
    assert_eq!(snapshot.usage_unavailable, None);
    // Lifetime fields remain unknown: the 30m class is not Anthropic's 5m.
    assert_eq!(snapshot.cache_creation_5m_tokens, None);
    assert_eq!(snapshot.cache_creation_1h_tokens, None);
}

#[test]
fn a_step_with_separate_reasoning_tokens_counts_them_as_output() {
    let mut usage = native::NativeUsage::default();
    let mut row = bedrock_step("root", "first");
    row["reasoning_tokens"] = json!(5);
    usage.ingest(Path::new("/retained/usage.jsonl"), &row);

    let snapshot = usage.snapshot().unwrap();
    assert_eq!(snapshot.input_tokens, Some(11));
    assert_eq!(snapshot.output_tokens, Some(12));
}

#[test]
fn bedrock_malformed_classes_are_unknown_and_missing_identity_is_ignored() {
    let path = Path::new("/retained/usage.jsonl");
    for bad in [Value::Null, json!(-1), json!(1.5), json!("17")] {
        let mut usage = native::NativeUsage::default();
        let mut row = bedrock_step("root", "first");
        row["cache_write_tokens"] = bad;
        usage.ingest(path, &row);
        usage.ingest(path, &bedrock_step("root", "second"));
        let snapshot = usage.snapshot().unwrap();
        assert_eq!(snapshot.cache_creation_tokens, None);
        assert_eq!(snapshot.input_tokens, Some(22));
        assert!(snapshot.usage_unavailable.is_some());
    }
    for key in ["session_id", "message_id", "part_id"] {
        let mut usage = native::NativeUsage::default();
        let mut row = bedrock_step("root", "first");
        row.as_object_mut().unwrap().remove(key);
        usage.ingest(path, &row);
        assert!(usage.snapshot().is_none());
    }
}

fn parse(text: &str) -> RunCostSnapshot {
    let mut accumulator = CostAccumulator::default();
    for line in text.lines().chain(text.lines()) {
        accumulator.ingest(
            Path::new("/transcript.jsonl"),
            &serde_json::from_str(line).unwrap(),
            false,
        );
    }
    accumulator.snapshot().unwrap()
}

#[test]
fn captured_grok_turns_include_cancelled_usage_without_double_counting() {
    let snapshot = parse(GROK);
    assert_eq!(snapshot.input_tokens, Some(2486));
    assert_eq!(snapshot.cache_read_tokens, Some(24576));
    assert_eq!(snapshot.output_tokens, Some(115));
    assert_eq!(snapshot.cache_creation_tokens, None);
    assert_eq!(snapshot.cache_creation_5m_tokens, None);
    assert_eq!(snapshot.cache_creation_1h_tokens, None);
    assert_eq!(snapshot.agent_active_ms, None);
    assert_eq!(snapshot.rounds, Some(2));
    assert_eq!(snapshot.model.as_deref(), Some("grok-4.5-build"));
    assert_eq!(snapshot.usage_unavailable, None);
}

#[test]
fn captured_agy_steps_report_fresh_input_and_unknown_cache_creation() {
    let snapshot = parse(AGY);
    assert_eq!(snapshot.input_tokens, Some(20570));
    assert_eq!(snapshot.cache_read_tokens, Some(8101));
    assert_eq!(snapshot.output_tokens, Some(109));
    assert_eq!(snapshot.cache_creation_tokens, None);
    assert_eq!(snapshot.agent_active_ms, None);
    assert_eq!(snapshot.rounds, Some(3));
    assert_eq!(snapshot.model.as_deref(), Some("gemini-3.8-flash-low"));
    assert_eq!(snapshot.usage_unavailable, None);
}

#[test]
fn captured_antigravity_claude_steps_keep_native_usage_and_model_identity() {
    for (fixture, model, input, cached, output) in [
        (
            include_str!(env!("AGY_CLAUDE_SONNET_CAPTURE")),
            "claude-sonnet-5-5-high",
            7603,
            53490,
            422,
        ),
        (
            include_str!(env!("AGY_CLAUDE_OPUS_CAPTURE")),
            "claude-opus-5-5-high",
            7582,
            53424,
            427,
        ),
    ] {
        // parse replays each capture twice; step identity must prevent doubling.
        let snapshot = parse(fixture);
        assert_eq!(snapshot.model.as_deref(), Some(model));
        assert!(!snapshot.model_mixed);
        assert_eq!(snapshot.input_tokens, Some(input));
        assert_eq!(snapshot.cache_read_tokens, Some(cached));
        assert_eq!(snapshot.output_tokens, Some(output));
        assert_eq!(snapshot.rounds, Some(4));
        assert_eq!(snapshot.cache_creation_tokens, None);
        assert_eq!(snapshot.cache_creation_5m_tokens, None);
        assert_eq!(snapshot.cache_creation_1h_tokens, None);
        assert_eq!(snapshot.agent_active_ms, None);
        assert_eq!(snapshot.usage_unavailable, None);
    }
}

#[test]
fn absent_invalid_and_partial_usage_remain_unknown() {
    for text in [
        json!({"type":"PLANNER_RESPONSE", "step_index":1}).to_string(),
        json!({"type":"PLANNER_RESPONSE", "step_index":1, "input_tokens":-1,
            "output_tokens":"20", "cache_read_tokens":null})
        .to_string(),
        json!({"method":"_x.ai/session/update","params":{"update":{
            "sessionUpdate":"turn_completed","prompt_id":"missing"}}})
        .to_string(),
        json!({"method":"_x.ai/session/update","params":{"update":{
            "sessionUpdate":"turn_completed","prompt_id":"invalid",
            "usage":{"inputTokens":2,"cachedReadTokens":3}}}})
        .to_string(),
    ] {
        let snapshot = parse(&text);
        assert_eq!(snapshot.input_tokens, None);
        assert_eq!(snapshot.output_tokens, None);
        assert!(snapshot.usage_unavailable.is_some());
    }
    let snapshot = parse(&format!(
        "{AGY}{}\n",
        json!({"type":"PLANNER_RESPONSE", "step_index":99})
    ));
    assert_eq!(
        snapshot.input_tokens, None,
        "a partial sum is not a complete run measurement"
    );
    assert_eq!(snapshot.rounds, Some(4));
}

#[test]
fn step_revisions_replace_usage_and_separate_transcripts_do_not_collide() {
    let mut accumulator = CostAccumulator::default();
    let mut step = json!({"type":"PLANNER_RESPONSE", "source":"MODEL", "step_index":1,
        "input_tokens":10, "output_tokens":0, "cache_read_tokens":0, "model":"first"});
    accumulator.ingest(Path::new("/one"), &step, false);
    step["output_tokens"] = json!(3);
    accumulator.ingest(Path::new("/one"), &step, false);
    step["model"] = json!("second");
    accumulator.ingest(Path::new("/two"), &step, false);
    let snapshot = accumulator.snapshot().unwrap();
    assert_eq!(snapshot.input_tokens, Some(20));
    assert_eq!(snapshot.output_tokens, Some(6));
    assert_eq!(snapshot.cache_read_tokens, Some(0));
    assert_eq!(snapshot.model, None);
    assert_eq!(snapshot.rounds, Some(2));
}

fn grok_turn(prompt_id: &str, usage: serde_json::Value) -> String {
    json!({"method":"_x.ai/session/update","params":{"update":{
        "sessionUpdate":"turn_completed","prompt_id":prompt_id,
        "usage":usage}}})
    .to_string()
}

fn record_from_snapshot(run_id: &str, snapshot: RunCostSnapshot) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id(run_id)
        .execution_id("exec_1")
        .work_item_id("task_1")
        .work_item_name("t")
        .execution_kind("chore_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .maybe_input_tokens(snapshot.input_tokens)
        .maybe_output_tokens(snapshot.output_tokens)
        .maybe_cache_creation_tokens(snapshot.cache_creation_tokens)
        .maybe_cache_read_tokens(snapshot.cache_read_tokens)
        .maybe_usage_unavailable(snapshot.usage_unavailable)
        .build()
}

fn fully_measured_claude_run() -> CostRunRecord {
    CostRunRecord::builder()
        .run_id("run_claude")
        .execution_id("exec_1")
        .work_item_id("task_1")
        .work_item_name("t")
        .execution_kind("chore_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .input_tokens(100)
        .output_tokens(40)
        .cache_creation_tokens(10)
        .cache_read_tokens(5)
        .build()
}

#[test]
fn grok_turn_without_input_still_reports_known_output_and_cache_read() {
    let snapshot = parse(&grok_turn("partial", json!({"outputTokens":50,"cachedReadTokens":20})));
    assert_eq!(snapshot.input_tokens, None);
    assert_eq!(snapshot.output_tokens, Some(50));
    assert_eq!(snapshot.cache_read_tokens, Some(20));
    assert_eq!(snapshot.cache_creation_tokens, None);
    assert_eq!(snapshot.agent_active_ms, None);
    let records = [record_from_snapshot("run_partial", snapshot)];
    let report = cost_report::build_window_cost_report(0, i64::MAX, &records, false, 0);
    assert_eq!(report.overall.runs_measured, 1);
    assert_eq!(report.overall.runs_unmeasured, 0);
    assert_eq!(report.overall.input_tokens, None);
    assert_eq!(report.overall.output_tokens, Some(50));
    assert_eq!(report.overall.cache_creation_tokens, None);
    assert_eq!(report.overall.cache_read_tokens, Some(20));
    assert!(report.overall.tokens_partial);
    assert_eq!(report.overall.total_tokens, 70);
    let top = cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
    assert_eq!(top.rows.len(), 1);
    assert_eq!(top.rows[0].total_tokens, 70);
    assert!(top.rows[0].tokens_partial);
    assert_eq!(top.excluded_unmeasured_count, 0);
}

#[test]
fn grok_partial_turn_mixed_with_complete_run_keeps_known_as_partial_sums() {
    let partial = record_from_snapshot(
        "run_partial",
        parse(&grok_turn("partial", json!({"outputTokens":50,"cachedReadTokens":20}))),
    );
    let records = vec![fully_measured_claude_run(), partial];
    let report = cost_report::build_window_cost_report(0, i64::MAX, &records, false, 0);
    assert_eq!(report.overall.runs_measured, 2);
    assert_eq!(report.overall.input_tokens, None);
    assert_eq!(report.overall.output_tokens, Some(90));
    assert_eq!(report.overall.cache_creation_tokens, None);
    assert_eq!(report.overall.cache_read_tokens, Some(25));
    assert!(report.overall.tokens_partial);
    assert_eq!(report.overall.total_tokens, 225);
    let top = cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
    assert_eq!(top.rows.len(), 2);
    assert_eq!(top.rows[0].run_id, "run_claude");
    assert_eq!(top.rows[0].total_tokens, 155);
    assert_eq!(top.rows[1].run_id, "run_partial");
    assert_eq!(top.rows[1].total_tokens, 70);
}

#[test]
fn native_capture_shape_prices_subscription_models_with_unreported_cache_writes() {
    for (driver, snapshot, model) in [
        ("grok", parse(GROK), "grok-4.6-build"),
        ("agy", parse(AGY), "gemini-4-neon-high"),
        (
            "agy-3p",
            parse(include_str!(env!("AGY_CLAUDE_SONNET_CAPTURE"))),
            "claude-sonnet-5-5-high",
        ),
    ] {
        let mut record = record_from_snapshot("run_native", snapshot);
        record.driver = Some(driver.to_owned());
        record.model = Some(model.to_owned());
        assert_eq!(record.cache_creation_tokens, None, "{driver}");
        let report = cost_report::build_window_cost_report(0, i64::MAX, &[record], true, 0);
        assert!(report.overall.estimated_usd.is_some(), "{driver} {model}");
        assert_eq!(report.overall.cache_creation_tokens, None, "{driver}");
        assert!(
            report
                .overall
                .pricing_notes
                .iter()
                .any(|s| s == "API-equivalent estimate (subscription driver)"),
            "{driver}: {:?}",
            report.overall.pricing_notes
        );
        assert!(
            report
                .overall
                .pricing_notes
                .iter()
                .any(|s| s.contains("cache writes were not reported")),
            "{driver}: {:?}",
            report.overall.pricing_notes
        );
        assert!(!report.overall.estimated_usd_partial, "{driver}");
        assert!(report.pricing_gaps.is_empty(), "{driver}: {:?}", report.pricing_gaps);
        assert_eq!(report.overall.subscription_estimated_usd, report.overall.estimated_usd);
    }
}

#[test]
fn kiro_turn_completion_without_turn_id_does_not_double_count_usage_summary() {
    let mut accumulator = CostAccumulator::default();
    let path = Path::new("/tmp/sessions/ws/kiro-sess/messages.jsonl");
    // Envelope `id` is a per-record event id, not a turn identity; lacking
    // turnId/executionId/promptId it must be skipped rather than keyed by `id`.
    accumulator.ingest(
        path,
        &json!({
            "id": "event-stream-1",
            "payload": {
                "type": "turn_completion",
                "credits": 0.05
            }
        }),
        false,
    );
    accumulator.ingest(
        path,
        &json!({
            "id": "event-summary-1",
            "payload": {
                "type": "usage_summary",
                "turnId": "turn-1",
                "promptTurnSummaries": [{"unit": "credit", "usage": 0.05}]
            }
        }),
        false,
    );
    let records = accumulator.provider_credit_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].turn_id.as_deref(), Some("turn-1"));
    assert_eq!(records[0].amounts.len(), 1);
    assert!((records[0].amounts[0].amount - 0.05).abs() < 1e-12);
}

#[test]
fn kiro_credit_parser_rejects_unmeasured_shapes_and_unitless_usage() {
    let mut accumulator = CostAccumulator::default();
    let path = Path::new("/tmp/sessions/ws/kiro-sess/messages.jsonl");
    for record in [
        json!({"id": "u1", "payload": {"type": "usage_summary", "turnId": "t1", "usage": 42}}),
        json!({"id": "u2", "payload": {"type": "usage_summary", "turnId": "t1", "credits": 42}}),
        json!({"id": "u3", "payload": {"type": "usage_summary", "turnId": "t1", "promptTurnSummaries": [{"unit": "tokens", "usage": 42}]}}),
        json!({"id": "u4", "payload": {"type": "usage_summary", "turnId": "t1", "promptTurnSummaries": [{"unit": "kiro_credit", "usage": 42}]}}),
        json!({"id": "u5", "payload": {"type": "usage_summary", "turnId": "t1", "promptTurnSummaries": [{"unit": "credit", "amount": 42}]}}),
        json!({"id": "u6", "payload": {"type": "turn_completion", "turnId": "t1", "usage": 42}}),
        json!({"id": "u7", "payload": {"type": "turn_completion", "turnId": "t1", "credit_split": {"main": 1.0}}}),
        json!({"id": "u8", "payload": {"type": "turn_completion", "turnId": "t1", "split": {"main": 1.0}}}),
        json!({"id": "u9", "payload": {"type": "turn_completion", "turnId": "t1", "totalCredits": 1.0}}),
        json!({"id": "u10", "payload": {"type": "session_usage", "credits": {"amount": 1.0}}}),
        json!({"id": "u11", "payload": {"type": "metadata", "turnId": "t1", "meteringUsage": [{"unit": "percent", "usage": 57.7}]}}),
        json!({"id": "u12", "payload": {"type": "metadata", "turnId": "t1", "meteringUsage": [{"unit": "credit", "value": 1.0}]}}),
    ] {
        accumulator.ingest(path, &record, false);
    }
    assert!(
        accumulator.provider_credit_records().is_empty(),
        "unmeasured shapes and unit-less usage must not be parsed as credits"
    );
}

// Recorded redacted transcripts reused for completed/stopped paths:
// `claude_2_1_336_tui.jsonl`, `claude_2_1_336_aborted.jsonl`, `codex_0_169_complete.jsonl`,
// `codex_0_169_aborted.jsonl`, `grok_turns.jsonl`. The `*_synthetic_failed.jsonl` /
// `agy_synthetic_stopped.jsonl` siblings are hand-authored dialect rows, not
// captured sessions, so failed/cancelled shapes can be asserted without a live
// provider run. There is no recorded `usage.json` sidecar in-tree; sidecar tests
// below are synthetic JSON whose `turnId` matches the recorded Grok `prompt_id`
// in `grok_turns.jsonl`.
const CLAUDE_COMPLETED: &str = include_str!("testdata/claude_2_1_336_tui.jsonl");
const CLAUDE_STOPPED: &str = include_str!("testdata/claude_2_1_336_aborted.jsonl");
const CLAUDE_FAILED: &str = include_str!("testdata/claude_synthetic_failed.jsonl");
const CODEX_COMPLETED: &str = include_str!("testdata/codex_0_169_complete.jsonl");
const CODEX_STOPPED: &str = include_str!("testdata/codex_0_169_aborted.jsonl");
const CODEX_FAILED: &str = include_str!("testdata/codex_synthetic_failed.jsonl");
const GROK_FAILED: &str = include_str!("testdata/grok_synthetic_failed.jsonl");
const AGY_FAILED: &str = include_str!("testdata/agy_synthetic_failed.jsonl");
const AGY_STOPPED: &str = include_str!("testdata/agy_synthetic_stopped.jsonl");

#[test]
fn completed_failed_and_stopped_fixtures_capture_usage_and_cache_nulls_for_all_drivers() {
    // Claude: completed, failed (with trailing `<synthetic>` error placeholder),
    // and stopped runs all record real model tokens and measured `0` cache writes.
    let claude_done = parse(CLAUDE_COMPLETED);
    assert_eq!(claude_done.input_tokens, Some(1));
    assert_eq!(claude_done.output_tokens, Some(2));
    assert_eq!(claude_done.cache_creation_tokens, Some(0));
    assert_eq!(claude_done.cache_read_tokens, Some(0));
    assert_eq!(claude_done.rounds, Some(1));

    let claude_failed = parse(CLAUDE_FAILED);
    assert_eq!(claude_failed.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(claude_failed.input_tokens, Some(420));
    // `output_tokens` (95) includes `output_tokens_details.thinking_tokens` (41).
    assert_eq!(claude_failed.output_tokens, Some(95));
    assert_eq!(claude_failed.cache_creation_tokens, Some(0));
    assert_eq!(claude_failed.cache_read_tokens, Some(12_800));
    // Trailing `<synthetic>` 529 placeholder is not counted as a model call.
    assert_eq!(claude_failed.rounds, Some(1));

    let claude_stopped = parse(CLAUDE_STOPPED);
    assert_eq!(claude_stopped.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(claude_stopped.input_tokens, Some(1));
    assert_eq!(claude_stopped.output_tokens, Some(2));
    assert_eq!(claude_stopped.cache_creation_tokens, Some(0));
    assert_eq!(claude_stopped.rounds, Some(1));

    // Codex: completed, failed, and stopped runs all record tokens while
    // OpenAI's unreported cache writes stay `None` (`NULL`), never `0`.
    let codex_done = parse(CODEX_COMPLETED);
    assert_eq!(codex_done.input_tokens, Some(17_096));
    assert_eq!(codex_done.cache_read_tokens, Some(13_440));
    assert_eq!(codex_done.output_tokens, Some(8));
    assert_eq!(codex_done.cache_creation_tokens, None);
    assert_eq!(codex_done.rounds, Some(1));

    let codex_failed = parse(CODEX_FAILED);
    assert_eq!(codex_failed.model.as_deref(), Some("gpt-5.6-terra"));
    assert_eq!(codex_failed.input_tokens, Some(16_400));
    assert_eq!(codex_failed.cache_read_tokens, Some(12_288));
    // `output_tokens` (140) includes `reasoning_output_tokens` (92).
    assert_eq!(codex_failed.output_tokens, Some(140));
    assert_eq!(codex_failed.cache_creation_tokens, None);
    assert_eq!(codex_failed.rounds, Some(1));

    let codex_stopped = parse(CODEX_STOPPED);
    assert_eq!(codex_stopped.input_tokens, Some(17_105));
    assert_eq!(codex_stopped.cache_read_tokens, Some(0));
    assert_eq!(codex_stopped.output_tokens, Some(49));
    assert_eq!(codex_stopped.cache_creation_tokens, None);
    assert_eq!(codex_stopped.rounds, Some(1));

    // Grok: stopped (`cancelled` line 1), completed (`end_turn` line 2), and
    // failed (`error` + trailing 0-call rejected prompt) all preserve real usage
    // with `cache_creation_tokens == None`.
    let mut grok_lines = GROK.lines();
    let grok_stopped = parse(grok_lines.next().unwrap());
    assert_eq!(grok_stopped.model.as_deref(), Some("grok-4.5-build"));
    assert_eq!(grok_stopped.input_tokens, Some(13_463 - 11_136));
    assert_eq!(grok_stopped.cache_read_tokens, Some(11_136));
    assert_eq!(grok_stopped.output_tokens, Some(82));
    assert_eq!(grok_stopped.cache_creation_tokens, None);
    assert_eq!(grok_stopped.rounds, Some(1));

    let grok_done = parse(grok_lines.next().unwrap());
    assert_eq!(grok_done.model.as_deref(), Some("grok-4.5-build"));
    assert_eq!(grok_done.input_tokens, Some(13_599 - 13_440));
    assert_eq!(grok_done.cache_read_tokens, Some(13_440));
    assert_eq!(grok_done.output_tokens, Some(33));
    assert_eq!(grok_done.cache_creation_tokens, None);
    assert_eq!(grok_done.rounds, Some(1));

    let grok_failed = parse(GROK_FAILED);
    assert_eq!(grok_failed.model.as_deref(), Some("grok-4.6"));
    assert_eq!(grok_failed.input_tokens, Some(15_200 - 12_800));
    assert_eq!(grok_failed.cache_read_tokens, Some(12_800));
    assert_eq!(grok_failed.output_tokens, Some(180));
    assert_eq!(grok_failed.cache_creation_tokens, None);
    // Second prompt failed with `modelCalls: 0` and omitted spend fields; must
    // not erase the first turn's measured usage.
    assert_eq!(grok_failed.rounds, Some(2));
    assert_eq!(grok_failed.usage_unavailable, None);

    // Antigravity (`agy` / `agy-3p`): completed, failed (`status: "ERROR"`),
    // and stopped (`status: "CANCELED"`) all retain completed `PLANNER_RESPONSE`
    // steps without letting the aborted final step wipe out earlier calls.
    let agy_done = parse(AGY);
    assert_eq!(agy_done.input_tokens, Some(20_570));
    assert_eq!(agy_done.output_tokens, Some(109));
    assert_eq!(agy_done.cache_creation_tokens, None);

    let agy_failed = parse(AGY_FAILED);
    assert_eq!(agy_failed.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(agy_failed.input_tokens, Some(8_420));
    assert_eq!(agy_failed.cache_read_tokens, Some(2_100));
    assert_eq!(agy_failed.output_tokens, Some(134));
    assert_eq!(agy_failed.cache_creation_tokens, None);
    assert_eq!(agy_failed.rounds, Some(1));
    assert_eq!(agy_failed.usage_unavailable, None);

    let agy_stopped = parse(AGY_STOPPED);
    assert_eq!(agy_stopped.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(agy_stopped.input_tokens, Some(9_100));
    assert_eq!(agy_stopped.cache_read_tokens, Some(3_200));
    assert_eq!(agy_stopped.output_tokens, Some(88));
    assert_eq!(agy_stopped.cache_creation_tokens, None);
    assert_eq!(agy_stopped.rounds, Some(1));
    assert_eq!(agy_stopped.usage_unavailable, None);
}

#[tokio::test]
async fn agy_subagents_and_grok_usage_sidecar_fold_without_double_counting() {
    let dir = tempfile::TempDir::new().unwrap();

    // 1. Antigravity parent + sibling subagent conversation under durable `sessions/`.
    let sessions = dir.path().join("agy-sessions");
    let parent_file = sessions
        .join("cid-parent")
        .join(".system_generated/logs/transcript_full.jsonl");
    let child_file = sessions
        .join("cid-subagent")
        .join(".system_generated/logs/transcript_full.jsonl");
    std::fs::create_dir_all(parent_file.parent().unwrap()).unwrap();
    std::fs::create_dir_all(child_file.parent().unwrap()).unwrap();
    std::fs::write(&parent_file, AGY_STOPPED).unwrap();
    std::fs::write(
        &child_file,
        format!(
            "{}\n",
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "model": "gemini-4-neon",
                "input_tokens": 1500,
                "cache_read_tokens": 400,
                "output_tokens": 22
            })
        ),
    )
    .unwrap();

    let mut agy_tail = RunCostTail::default();
    agy_tail
        .poll(&parent_file, Some(&sessions), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let agy_snap = agy_tail.snapshot().unwrap();
    assert_eq!(agy_snap.input_tokens, Some(9_100 + 1_500));
    assert_eq!(agy_snap.cache_read_tokens, Some(3_200 + 400));
    assert_eq!(agy_snap.output_tokens, Some(88 + 22));
    assert_eq!(agy_snap.rounds, Some(2));
    // Parent context shape is never overwritten by the subagent's smaller prompt.
    assert_eq!(agy_snap.first_call_context_tokens, Some(9_100 + 3_200));
    assert_eq!(agy_snap.peak_context_tokens, Some(9_100 + 3_200));

    // 2. Grok `usage.json` sidecar recovers a turn missing from `updates.jsonl`
    // and deduplicates a turn already present in `updates.jsonl`.
    let grok_dir = dir.path().join("grok-session");
    std::fs::create_dir_all(&grok_dir).unwrap();
    let updates_path = grok_dir.join("updates.jsonl");
    std::fs::write(&updates_path, format!("{}\n", GROK.lines().next().unwrap())).unwrap();
    std::fs::write(
        grok_dir.join("usage.json"),
        serde_json::to_string(&json!({
            "primaryModelId": "grok-4.5-build",
            "turns": [
                {
                    "turnNumber": 1,
                    "turnId": "bd2b5cb3-efcb-4484-81e0-2fc185efcb76",
                    "inputTokens": 13463,
                    "cachedReadTokens": 11136,
                    "outputTokens": 82,
                    "modelCalls": 1,
                    "modelUsage": {"grok-4.5-build": {"inputTokens": 13463, "cacheReadInputTokens": 11136, "outputTokens": 82}}
                },
                {
                    "turnNumber": 2,
                    "turnId": "turn-sidecar-only",
                    "inputTokens": 5000,
                    "cachedReadTokens": 4000,
                    "outputTokens": 60,
                    "modelCalls": 1,
                    "modelUsage": {"grok-4.5-build": {"inputTokens": 5000, "cacheReadInputTokens": 4000, "outputTokens": 60}}
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut grok_tail = RunCostTail::default();
    grok_tail
        .poll(&updates_path, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let grok_snap = grok_tail.snapshot().unwrap();
    assert_eq!(grok_snap.input_tokens, Some((13_463 - 11_136) + (5_000 - 4_000)));
    assert_eq!(grok_snap.cache_read_tokens, Some(11_136 + 4_000));
    assert_eq!(grok_snap.output_tokens, Some(82 + 60));
    assert_eq!(grok_snap.rounds, Some(2));
}

fn write_grok_usage(path: &Path, body: serde_json::Value) {
    std::fs::write(path, serde_json::to_string(&body).unwrap()).unwrap();
}

fn grok_usage_turn(turn_id: &str, input: i64, cached: i64, output: i64, calls: i64) -> serde_json::Value {
    json!({
        "turnId": turn_id,
        "inputTokens": input,
        "cachedReadTokens": cached,
        "outputTokens": output,
        "modelCalls": calls,
        "modelUsage": {"grok-4.5-build": {
            "inputTokens": input,
            "cacheReadInputTokens": cached,
            "outputTokens": output
        }}
    })
}

#[tokio::test]
async fn grok_sidecar_replaces_snapshots_and_drops_summary_once_turns_exist() {
    let dir = tempfile::TempDir::new().unwrap();
    let grok_dir = dir.path().join("session");
    std::fs::create_dir_all(&grok_dir).unwrap();
    let updates = grok_dir.join("updates.jsonl");
    let usage = grok_dir.join("usage.json");
    // Sidecar-only: no updates.jsonl. Summary-only first observation.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 1000,
            "cachedReadTokens": 400,
            "outputTokens": 10,
            "modelCalls": 1
        }),
    );
    let mut tail = RunCostTail::default();
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let first = tail.snapshot().unwrap();
    assert_eq!(first.input_tokens, Some(600));
    assert_eq!(first.output_tokens, Some(10));

    // Later cumulative summary replaces the frozen first observation.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 2500,
            "cachedReadTokens": 1000,
            "outputTokens": 40,
            "modelCalls": 2
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let grown = tail.snapshot().unwrap();
    assert_eq!(grown.input_tokens, Some(1500));
    assert_eq!(grown.output_tokens, Some(40));
    assert_eq!(grown.rounds, Some(2));

    // Per-turn rows retire the summary so they are never summed together.
    // `turnId` matches the recorded Grok `prompt_id` dialect (`grok_turns.jsonl`).
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 2500,
            "cachedReadTokens": 1000,
            "outputTokens": 40,
            "modelCalls": 2,
            "turns": [
                grok_usage_turn("bd2b5cb3-efcb-4484-81e0-2fc185efcb76", 13463, 11136, 82, 1),
                grok_usage_turn("turn-sidecar-only", 5000, 4000, 60, 1)
            ]
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let per_turn = tail.snapshot().unwrap();
    assert_eq!(per_turn.input_tokens, Some((13_463 - 11_136) + (5_000 - 4_000)));
    assert_eq!(per_turn.output_tokens, Some(82 + 60));
    assert_eq!(per_turn.rounds, Some(2));

    // Increasing values for one sidecar turn replace the prior snapshot.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "turns": [
                grok_usage_turn("bd2b5cb3-efcb-4484-81e0-2fc185efcb76", 20000, 15000, 100, 1),
                grok_usage_turn("turn-sidecar-only", 5000, 4000, 60, 1)
            ]
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let replaced = tail.snapshot().unwrap();
    assert_eq!(replaced.input_tokens, Some((20_000 - 15_000) + (5_000 - 4_000)));
    assert_eq!(replaced.output_tokens, Some(100 + 60));

    // Turns without turnId/prompt_id are skipped rather than keyed as turn-n/idx-n.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "turns": [
                grok_usage_turn("bd2b5cb3-efcb-4484-81e0-2fc185efcb76", 20000, 15000, 100, 1),
                {
                    "turnNumber": 9,
                    "inputTokens": 9999,
                    "cachedReadTokens": 0,
                    "outputTokens": 9,
                    "modelCalls": 1
                }
            ]
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let skipped = tail.snapshot().unwrap();
    assert_eq!(skipped.input_tokens, Some(20_000 - 15_000));
    assert_eq!(skipped.output_tokens, Some(100));
}

fn grok_turn_usage(prompt_id: &str, input: i64, cached: i64, output: i64, calls: i64) -> String {
    json!({"method":"_x.ai/session/update","params":{"update":{
    "sessionUpdate":"turn_usage","prompt_id":prompt_id,
    "usage":{
        "inputTokens":input,"cachedReadTokens":cached,"outputTokens":output,
        "modelCalls":calls,
        "modelUsage":{"grok-4.5-build":{
            "inputTokens":input,"cacheReadInputTokens":cached,"outputTokens":output
        }}
    }}}})
    .to_string()
}

fn fold_once(text: &str) -> RunCostSnapshot {
    let mut accumulator = CostAccumulator::default();
    for line in text.lines() {
        accumulator.ingest(
            Path::new("/transcript.jsonl"),
            &serde_json::from_str(line).unwrap(),
            false,
        );
    }
    accumulator.snapshot().unwrap()
}

#[test]
fn grok_turn_usage_rows_keep_latest_until_turn_completed_replaces() {
    let first = grok_turn_usage("p1", 110, 10, 5, 1);
    let second = grok_turn_usage("p1", 220, 20, 7, 1);
    let latest = fold_once(&format!("{first}\n{second}\n"));
    assert_eq!(latest.input_tokens, Some(220 - 20));
    assert_eq!(latest.cache_read_tokens, Some(20));
    assert_eq!(latest.output_tokens, Some(7));
    assert_eq!(latest.rounds, Some(1));

    let completed = grok_turn(
        "p1",
        json!({
            "inputTokens": 500, "cachedReadTokens": 100, "outputTokens": 9, "modelCalls": 2,
            "modelUsage": {"grok-4.5-build": {
                "inputTokens": 500, "cacheReadInputTokens": 100, "outputTokens": 9
            }}
        }),
    );
    let replaced = fold_once(&format!("{first}\n{second}\n{completed}\n"));
    assert_eq!(replaced.input_tokens, Some(500 - 100));
    assert_eq!(replaced.cache_read_tokens, Some(100));
    assert_eq!(replaced.output_tokens, Some(9));
    assert_eq!(replaced.rounds, Some(2));
}

#[tokio::test]
async fn grok_sidecar_summary_wins_when_it_exceeds_truncated_per_turn_total() {
    let dir = tempfile::TempDir::new().unwrap();
    let grok_dir = dir.path().join("session");
    std::fs::create_dir_all(&grok_dir).unwrap();
    let updates = grok_dir.join("updates.jsonl");
    let usage = grok_dir.join("usage.json");
    std::fs::write(&updates, format!("{}\n", GROK.lines().next().unwrap())).unwrap();
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 20000,
            "cachedReadTokens": 15000,
            "outputTokens": 200,
            "modelCalls": 3
        }),
    );
    let mut tail = RunCostTail::default();
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let snapshot = tail.snapshot().unwrap();
    // Truncated updates.jsonl has one turn (13463/11136/82); the session
    // summary is larger, so it is the run total.
    assert_eq!(snapshot.input_tokens, Some(20_000 - 15_000));
    assert_eq!(snapshot.cache_read_tokens, Some(15_000));
    assert_eq!(snapshot.output_tokens, Some(200));
    assert_eq!(snapshot.rounds, Some(3));
}

#[test]
fn agy_user_input_is_an_open_turn_until_planner_response_settles() {
    let mut timing = super::active_time::ActiveTime::default();
    timing.ingest(&json!({"type":"USER_INPUT","step_index":1}));
    assert!(timing.has_open_turn());
    timing.ingest(&json!({
        "type":"PLANNER_RESPONSE",
        "source":"MODEL",
        "status":"PENDING",
        "step_index":1
    }));
    assert!(timing.has_open_turn());
    timing.ingest(&json!({
        "type":"PLANNER_RESPONSE",
        "source":"MODEL",
        "status":"DONE",
        "step_index":1,
        "input_tokens":10,
        "output_tokens":2,
        "cache_read_tokens":0
    }));
    assert!(!timing.has_open_turn());
}

fn ingest_turn(
    native: &mut native::NativeUsage,
    updates: &Path,
    prompt_id: &str,
    input: i64,
    cached: i64,
    output: i64,
) {
    let line = grok_turn(
        prompt_id,
        json!({
            "inputTokens": input, "cachedReadTokens": cached, "outputTokens": output, "modelCalls": 1,
            "modelUsage": {"grok-4.5-build": {
                "inputTokens": input, "cacheReadInputTokens": cached, "outputTokens": output
            }}
        }),
    );
    native.ingest(updates, &serde_json::from_str(&line).unwrap());
}

#[test]
fn grok_summary_win_keeps_transcript_turns_across_polls_and_unreadable_sidecar() {
    let updates = Path::new("/session/updates.jsonl");
    let mut live = native::NativeUsage::default();
    ingest_turn(&mut live, updates, "p1", 1_000, 0, 10);
    // Truncated updates: the cumulative summary exceeds the one per-turn row.
    live.ingest_grok_usage_file(
        updates,
        &json!({"primaryModelId": "grok-4.5-build", "inputTokens": 5_000, "cachedReadTokens": 0,
                "outputTokens": 50, "modelCalls": 3}),
    );
    assert_eq!(live.snapshot().unwrap().input_tokens, Some(5_000));

    // The sidecar is unreadable on later polls (no `ingest_grok_usage_file`),
    // yet new transcript turns keep arriving. Neither the stale summary nor the
    // earlier turn may be lost or double counted.
    ingest_turn(&mut live, updates, "p2", 4_000, 0, 40);
    ingest_turn(&mut live, updates, "p3", 3_000, 0, 30);
    let live_snapshot = live.snapshot().unwrap();
    assert_eq!(live_snapshot.input_tokens, Some(1_000 + 4_000 + 3_000));
    assert_eq!(live_snapshot.output_tokens, Some(10 + 40 + 30));

    // A sidecar that is still stale on the next successful read changes nothing.
    live.ingest_grok_usage_file(
        updates,
        &json!({"primaryModelId": "grok-4.5-build", "inputTokens": 5_000, "cachedReadTokens": 0,
                "outputTokens": 50, "modelCalls": 3}),
    );
    assert_eq!(live.snapshot().unwrap().input_tokens, live_snapshot.input_tokens);

    // A fresh capture of the same files agrees with the live incremental one.
    let mut fresh = native::NativeUsage::default();
    for (id, input, output) in [("p1", 1_000, 10), ("p2", 4_000, 40), ("p3", 3_000, 30)] {
        ingest_turn(&mut fresh, updates, id, input, 0, output);
    }
    fresh.ingest_grok_usage_file(
        updates,
        &json!({"primaryModelId": "grok-4.5-build", "inputTokens": 5_000, "cachedReadTokens": 0,
                "outputTokens": 50, "modelCalls": 3}),
    );
    assert_eq!(fresh.snapshot().unwrap().input_tokens, live_snapshot.input_tokens);
}

#[test]
fn grok_turn_usage_with_unknown_count_keeps_the_total_unknown() {
    let first = grok_turn_usage("p1", 110, 10, 5, 1);
    for field in ["inputTokens", "outputTokens", "cachedReadTokens"] {
        for invalid in [serde_json::Value::Null, json!("invalid"), json!(-1)] {
            let mut usage = json!({"inputTokens":220,"outputTokens":7,"cachedReadTokens":20,"modelCalls":1});
            if invalid.is_null() {
                usage.as_object_mut().unwrap().remove(field);
            } else {
                usage[field] = invalid;
            }
            let second = json!({"method":"_x.ai/session/update","params":{"update":{
                "sessionUpdate":"turn_usage","prompt_id":"p1","usage":usage}}});
            let merged = fold_once(&format!("{first}\n{second}\n"));
            let total = match field {
                "inputTokens" => merged.input_tokens,
                "outputTokens" => merged.output_tokens,
                _ => merged.cache_read_tokens,
            };
            assert_eq!(total, None, "{field}: {second}");
            assert!(merged.usage_unavailable.is_some(), "{field}: {second}");
        }
    }
}

#[test]
fn grok_turn_usage_without_single_call_delta_signal_keeps_the_latest_row() {
    // A row reporting several model calls may be cumulative within the turn.
    let first = grok_turn_usage("p1", 110, 10, 5, 1);
    let cumulative = grok_turn_usage("p1", 330, 30, 12, 2);
    let merged = fold_once(&format!("{first}\n{cumulative}\n"));
    assert_eq!(merged.input_tokens, Some(330 - 30));
    assert_eq!(merged.output_tokens, Some(12));
    assert_eq!(merged.rounds, Some(2));
}
