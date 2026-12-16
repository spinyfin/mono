//! Round attribution on recorded transcripts: each round's tokens land on the
//! class of the call that caused it, and the classes add up to the run total.
//!
//! `codex_poll_rounds.jsonl` is the call, output and usage rows of a recorded
//! Codex rollout that polls a long command. `claude_split_rounds.jsonl` is a
//! recorded Claude Code session cut to its first four rounds, with text and
//! commands redacted; it keeps the split messages and interleaved tool results.

use super::*;
use boss_protocol::{RoundTokens, RunToolCalls, ToolCallClass, ToolClassTokens};
use boss_usage_report::{RunTokens, normalise_run_tokens};
use serde_json::json;

const CODEX: &str = include_str!("testdata/codex_poll_rounds.jsonl");
const CLAUDE: &str = include_str!("testdata/claude_split_rounds.jsonl");
const AGY: &str = include_str!("testdata/agy_planner.jsonl");
const AGY_FAILED: &str = include_str!("testdata/agy_synthetic_failed.jsonl");
const GROK: &str = include_str!("testdata/grok_turns.jsonl");

fn ingest(accumulator: &mut CostAccumulator, path: &str, text: &str) {
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        accumulator.ingest(Path::new(path), &serde_json::from_str(line).unwrap(), false);
    }
}

fn calls_of(accumulator: &CostAccumulator) -> Option<RunToolCalls> {
    let json = accumulator.snapshot()?.tool_calls_json?;
    Some(RunToolCalls::decode_json(&json).expect("valid RunToolCalls JSON"))
}

/// Attribution of `text`, replayed twice, checked against the run's own total.
fn attributed(driver: &str, text: &str) -> ToolClassTokens {
    let mut accumulator = CostAccumulator::default();
    ingest(&mut accumulator, "/transcript.jsonl", text);
    ingest(&mut accumulator, "/transcript.jsonl", text);
    let rounds = calls_of(&accumulator).unwrap().round_tokens.unwrap();
    let snapshot = accumulator.snapshot().unwrap();
    let recorded = normalise_run_tokens(
        Some(driver),
        RunTokens {
            input: snapshot.input_tokens,
            output: snapshot.output_tokens,
            cache_creation: snapshot.cache_creation_tokens,
            cache_read: snapshot.cache_read_tokens,
        },
    );
    let sum = rounds.attributed();
    assert_eq!(sum.total(), recorded.known_total(), "{driver} rounds add up to the run");
    assert_eq!(Some(sum.rounds), snapshot.rounds, "{driver} round count");
    rounds
}

fn tokens(rounds: i64, input: i64, output: i64, cache_creation: i64, cache_read: i64) -> RoundTokens {
    RoundTokens {
        rounds,
        input,
        output,
        cache_creation,
        cache_read,
    }
}

fn codex_call(id: &str, command: &str) -> String {
    let arguments = json!({"cmd": command}).to_string();
    json!({"type": "response_item", "payload": {
        "type": "function_call", "name": "exec_command", "call_id": id, "arguments": arguments
    }})
    .to_string()
}

/// Both forms in which newer Codex rollouts report one round.
fn codex_round(response: &str, input: i64, total: i64) -> String {
    let usage = |input: i64| json!({"input_tokens": input, "cached_input_tokens": 0, "output_tokens": 1});
    let record = json!({"type": "token_usage_record", "payload": {
        "thread_id": "t", "turn_id": "turn", "response_id": response, "usage": usage(input)
    }});
    let count = json!({"type": "event_msg", "timestamp": response, "payload": {"type": "token_count", "info": {
        "last_token_usage": usage(input),
        "total_token_usage": {"input_tokens": total, "cached_input_tokens": 0, "output_tokens": response.len()}
    }}});
    format!("{record}\n{count}")
}

#[test]
fn codex_rounds_are_charged_to_the_call_before_them() {
    let rounds = attributed("codex", CODEX);
    assert_eq!(rounds.no_tool_call, tokens(1, 2_991, 253, 0, 11_008));
    // The launch sleeps in a loop; the three rounds after it follow polls.
    assert_eq!(
        rounds.by_class,
        BTreeMap::from([
            (ToolCallClass::Wait, tokens(1, 712, 53, 0, 13_568)),
            (ToolCallClass::Poll, tokens(3, 1_389, 131, 0, 42_240)),
        ])
    );
}

#[test]
fn a_repeated_codex_token_count_is_not_a_round() {
    let repeated: String = CODEX
        .lines()
        .flat_map(|line| {
            let mut again: Value = serde_json::from_str(line).unwrap();
            let is_count = again.pointer("/payload/type").and_then(Value::as_str) == Some("token_count");
            again["timestamp"] = json!("2026-07-29T17:00:00.000Z");
            [Some(line.to_owned()), is_count.then(|| again.to_string())]
        })
        .flatten()
        .map(|line| line + "\n")
        .collect();
    let mut accumulator = CostAccumulator::default();
    ingest(&mut accumulator, "/transcript.jsonl", &repeated);
    assert_eq!(
        calls_of(&accumulator).unwrap().round_tokens,
        Some(attributed("codex", CODEX))
    );
}

#[test]
fn codex_usage_records_are_not_counted_again_as_token_counts() {
    let text = [
        codex_call("c1", "gh pr checks 7 --watch"),
        codex_round("r", 100, 100),
        codex_call("c2", "rg pattern src"),
        codex_call("c3", "bazel test //x"),
        codex_round("rr", 200, 300),
        codex_round("rrr", 300, 600),
    ]
    .join("\n");
    let mut accumulator = CostAccumulator::default();
    ingest(&mut accumulator, "/transcript.jsonl", &text);
    let rounds = calls_of(&accumulator).unwrap().round_tokens.unwrap();
    assert_eq!(rounds.no_tool_call, tokens(1, 100, 1, 0, 0));
    assert_eq!(
        rounds.by_class,
        BTreeMap::from([
            (ToolCallClass::CiWatch, tokens(1, 200, 1, 0, 0)),
            // Parallel calls: the whole round goes to the higher-precedence class.
            (ToolCallClass::BuildOrTest, tokens(1, 300, 1, 0, 0)),
        ])
    );
}

#[test]
fn a_new_codex_prompt_is_not_charged_to_the_previous_turns_call() {
    let text = [
        codex_call("c1", "bazel test //x"),
        codex_round("r", 100, 100),
        json!({"type": "event_msg", "payload": {"type": "task_started"}}).to_string(),
        codex_round("rr", 200, 300),
    ]
    .join("\n");
    let mut accumulator = CostAccumulator::default();
    ingest(&mut accumulator, "/transcript.jsonl", &text);
    let rounds = calls_of(&accumulator).unwrap().round_tokens.unwrap();
    assert_eq!(rounds.no_tool_call.rounds, 2);
    assert!(rounds.by_class.is_empty());
}

#[test]
fn codex_usage_that_outruns_the_total_is_left_unattributed() {
    let count = |timestamp: &str, last: i64, total: i64| {
        let usage = |input: i64| json!({"input_tokens": input, "cached_input_tokens": 0, "output_tokens": 1});
        json!({"type": "event_msg", "timestamp": timestamp, "payload": {"type": "token_count", "info": {
            "last_token_usage": usage(last), "total_token_usage": usage(total)
        }}})
        .to_string()
    };
    let text = [count("a", 100, 100), count("b", 500, 150)].join("\n");
    let mut accumulator = CostAccumulator::default();
    ingest(&mut accumulator, "/transcript.jsonl", &text);
    let rounds = calls_of(&accumulator).unwrap().round_tokens.unwrap();
    assert_eq!(rounds.attributed(), tokens(1, 100, 1, 0, 0));
}

#[test]
fn claude_rounds_are_charged_to_the_message_before_them() {
    let rounds = attributed("claude", CLAUDE);
    assert_eq!(rounds.no_tool_call, tokens(1, 2, 329, 73_238, 0));
    assert_eq!(
        rounds.by_class,
        BTreeMap::from([
            (ToolCallClass::Search, tokens(1, 2, 310, 18_055, 73_238)),
            (ToolCallClass::FileRead, tokens(2, 4, 704, 17_862, 187_294)),
        ])
    );
}

#[test]
fn a_claude_subagent_is_its_own_conversation() {
    let sidechain: String = CLAUDE
        .lines()
        .filter(|line| line.contains("\"assistant\""))
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            record["isSidechain"] = json!(true);
            record["agentId"] = json!("agent");
            let id = format!("sub_{}", record["message"]["id"].as_str().unwrap());
            record["message"]["id"] = json!(id);
            record.to_string() + "\n"
        })
        .collect();
    let mut lines: Vec<&str> = CLAUDE.lines().collect();
    let middle = lines.len() / 2;
    let sidechain: Vec<&str> = sidechain.lines().collect();
    lines.splice(middle..middle, sidechain);

    let alone = attributed("claude", CLAUDE);
    let both = attributed("claude", &lines.join("\n"));
    assert_eq!(both.no_tool_call.rounds, 2, "each conversation has its own first round");
    for (class, tokens) in &alone.by_class {
        assert_eq!(both.by_class[class].total(), 2 * tokens.total(), "{class}");
    }
}

#[test]
fn a_claude_message_copied_into_a_resumed_transcript_counts_once() {
    let mut resumed = CostAccumulator::default();
    let tail: Vec<&str> = CLAUDE.lines().skip(6).collect();
    ingest(&mut resumed, "/resumed.jsonl", &tail.join("\n"));
    let mut merged = CostAccumulator::default();
    ingest(&mut merged, "/transcript.jsonl", CLAUDE);
    merged.tool_calls.merge_from(&resumed.tool_calls);
    assert_eq!(
        calls_of(&merged).unwrap().round_tokens,
        Some(attributed("claude", CLAUDE))
    );
}

#[test]
fn antigravity_rounds_are_charged_to_the_step_before_them() {
    let rounds = attributed("agy", AGY);
    assert_eq!(rounds.no_tool_call, tokens(1, 9_413, 47, 0, 0));
    assert_eq!(
        rounds.by_class,
        BTreeMap::from([(ToolCallClass::Other, tokens(2, 11_157, 62, 0, 8_101))])
    );

    let building = AGY.replacen("echo AGY_CAPTURE_STDOUT\",\"IsDaemon", "bazel test //x\",\"IsDaemon", 1);
    let rounds = attributed("agy", &building);
    assert_eq!(
        rounds.by_class[&ToolCallClass::BuildOrTest],
        tokens(1, 5_501, 59, 0, 4_052)
    );
}

#[test]
fn an_antigravity_step_that_failed_unmeasured_is_not_a_round() {
    let rounds = attributed("agy", AGY_FAILED);
    assert_eq!(rounds.no_tool_call, tokens(1, 8_420, 134, 0, 2_100));
    assert!(rounds.by_class.is_empty());
}

#[test]
fn grok_reports_no_rounds_to_attribute() {
    let mut accumulator = CostAccumulator::default();
    ingest(&mut accumulator, "/updates.jsonl", GROK);
    assert!(accumulator.snapshot().unwrap().input_tokens.is_some());
    assert_eq!(calls_of(&accumulator), None);
}
