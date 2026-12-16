//! Per-run tool-call class tests: one test per class across Claude and Codex
//! (structured tools and approximate shell commands), first-written result byte
//! measurement, poll requested yield and wall-clock gap, replay idempotency,
//! subagent merging, NULL for drivers whose transcripts carry no captured tool
//! calls, and persistence through `RunCostCapture`.

use super::tool_classes::classify_shell_command;
use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use boss_protocol::{RunToolCalls, ToolCallClass, ToolCallClassSummary};
use serde_json::json;

const GROK: &str = include_str!("testdata/grok_turns.jsonl");
const AGY: &str = include_str!("testdata/agy_planner.jsonl");

/// Replay every line twice to prove counts, result bytes, and poll sums are
/// idempotent across restart replays.
fn tool_calls_of(text: &str) -> Option<RunToolCalls> {
    let mut accumulator = CostAccumulator::default();
    for line in text.lines().chain(text.lines()) {
        if line.trim().is_empty() {
            continue;
        }
        accumulator.ingest(
            Path::new("/transcript.jsonl"),
            &serde_json::from_str(line).unwrap(),
            false,
        );
    }
    let snapshot = accumulator.snapshot()?;
    snapshot
        .tool_calls_json
        .as_deref()
        .map(|json| serde_json::from_str(json).expect("valid RunToolCalls JSON"))
}

fn claude_call(ts: &str, msg_id: &str, call_id: &str, name: &str, input: serde_json::Value) -> String {
    format!(
        "{}\n",
        json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": msg_id,
                "model": "claude-opus-5-5",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
                "content": [{"type": "tool_use", "id": call_id, "name": name, "input": input}]
            }
        })
    )
}

fn claude_result(ts: &str, call_id: &str, content: serde_json::Value) -> String {
    format!(
        "{}\n",
        json!({
            "type": "user",
            "timestamp": ts,
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": call_id, "content": content}]
            }
        })
    )
}

fn codex_usage_line() -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": "2026-07-29T16:52:38.000Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 1000,
                        "cached_input_tokens": 800,
                        "cache_write_input_tokens": 0,
                        "output_tokens": 50
                    }
                }
            }
        })
    )
}

fn codex_fn_call(ts: &str, call_id: &str, name: &str, arguments: serde_json::Value) -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments.to_string()
            }
        })
    )
}

fn codex_custom_call(ts: &str, call_id: &str, name: &str, input: &str) -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "call_id": call_id,
                "name": name,
                "input": input
            }
        })
    )
}

fn codex_output(ts: &str, item_type: &str, call_id: &str, output: serde_json::Value) -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": item_type,
                "call_id": call_id,
                "output": output
            }
        })
    )
}

// ── One test per class (Claude + Codex) ───────────────────────────────────

#[test]
fn class_file_read_captures_claude_structured_and_shell_and_codex_shell_reads() {
    let claude = format!(
        "{}{}{}{}",
        claude_call(
            "2026-07-29T16:52:00.000Z",
            "m1",
            "tu-read",
            "Read",
            json!({"file_path": "/a.rs"})
        ),
        claude_result("2026-07-29T16:52:01.000Z", "tu-read", json!("fn main() {}\n")),
        claude_call(
            "2026-07-29T16:52:02.000Z",
            "m2",
            "tu-bash-read",
            "Bash",
            json!({"command": "sed -n '1,40p' /a.rs | head -n 20"})
        ),
        claude_result(
            "2026-07-29T16:52:03.000Z",
            "tu-bash-read",
            json!([{"type": "text", "text": "line1\n"}, {"type": "text", "text": "line2"}])
        ),
    );
    let summary = tool_calls_of(&claude).expect("claude tool calls");
    assert!(summary.shell_classes_approximate);
    assert_eq!(
        summary.file_read,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: ("fn main() {}\n".len() + "line1\n".len() + "line2".len()) as i64,
        }
    );
    assert_eq!(summary.total_calls(), 2);

    let codex = format!(
        "{}{}{}",
        codex_usage_line(),
        codex_fn_call(
            "2026-07-29T16:52:10.000Z",
            "c1",
            "exec_command",
            json!({"cmd": "jj diff -r @"})
        ),
        codex_output(
            "2026-07-29T16:52:11.000Z",
            "function_call_output",
            "c1",
            json!("diff --git")
        ),
    );
    let summary = tool_calls_of(&codex).expect("codex tool calls");
    assert!(summary.shell_classes_approximate);
    assert_eq!(
        summary.file_read,
        ToolCallClassSummary {
            calls: 1,
            result_bytes: "diff --git".len() as i64,
        }
    );
}

#[test]
fn class_search_captures_claude_grep_glob_and_codex_rg_search() {
    let claude = format!(
        "{}{}{}{}",
        claude_call(
            "2026-07-29T16:52:00.000Z",
            "m1",
            "tu-grep",
            "Grep",
            json!({"pattern": "ToolCallClass"})
        ),
        claude_result("2026-07-29T16:52:00.500Z", "tu-grep", json!("hit1\nhit2\n")),
        claude_call(
            "2026-07-29T16:52:01.000Z",
            "m2",
            "tu-glob",
            "Glob",
            json!({"pattern": "**/*.rs"})
        ),
        claude_result("2026-07-29T16:52:01.500Z", "tu-glob", json!("a.rs\n")),
    );
    let summary = tool_calls_of(&claude).expect("claude search");
    assert!(!summary.shell_classes_approximate, "structured tools alone are exact");
    assert_eq!(
        summary.search,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: ("hit1\nhit2\n".len() + "a.rs\n".len()) as i64,
        }
    );

    let codex = format!(
        "{}{}{}",
        codex_usage_line(),
        codex_custom_call(
            "2026-07-29T16:52:10.000Z",
            "c1",
            "exec",
            r#"const r = await tools.exec_command({"cmd":"rg -n ToolCallClass tools/boss | head -n 30"});"#
        ),
        codex_output(
            "2026-07-29T16:52:11.000Z",
            "custom_tool_call_output",
            "c1",
            json!("match:1")
        ),
    );
    let summary = tool_calls_of(&codex).expect("codex search");
    assert!(summary.shell_classes_approximate);
    assert_eq!(
        summary.search,
        ToolCallClassSummary {
            calls: 1,
            result_bytes: "match:1".len() as i64,
        }
    );
    assert_eq!(classify_shell_command("jj file list tools/boss"), ToolCallClass::Search);
    assert_eq!(classify_shell_command("git -C /repo grep foo"), ToolCallClass::Search);
}

#[test]
fn class_edit_captures_claude_edit_write_and_codex_apply_patch_and_shell_edit() {
    let claude = format!(
        "{}{}{}{}",
        claude_call("2026-07-29T16:52:00.000Z", "m1", "tu-edit", "Edit", json!({})),
        claude_result("2026-07-29T16:52:01.000Z", "tu-edit", json!("ok")),
        claude_call(
            "2026-07-29T16:52:02.000Z",
            "m2",
            "tu-fmt",
            "Bash",
            json!({"command": "bin/checkleft fix"})
        ),
        claude_result("2026-07-29T16:52:03.000Z", "tu-fmt", json!("fixed")),
    );
    let summary = tool_calls_of(&claude).expect("claude edit");
    assert!(summary.shell_classes_approximate);
    assert_eq!(
        summary.edit,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: 7,
        }
    );

    let codex = format!(
        "{}{}{}{}{}",
        codex_usage_line(),
        codex_custom_call(
            "2026-07-29T16:52:10.000Z",
            "c-patch",
            "apply_patch",
            "*** Begin Patch\n*** End Patch"
        ),
        codex_output(
            "2026-07-29T16:52:11.000Z",
            "custom_tool_call_output",
            "c-patch",
            json!("Success")
        ),
        codex_custom_call(
            "2026-07-29T16:52:12.000Z",
            "c-cell-patch",
            "exec",
            r#"await tools.apply_patch("*** Begin Patch\n*** End Patch");"#
        ),
        codex_output(
            "2026-07-29T16:52:13.000Z",
            "custom_tool_call_output",
            "c-cell-patch",
            json!("Patched")
        ),
    );
    let summary = tool_calls_of(&codex).expect("codex edit");
    assert!(!summary.shell_classes_approximate);
    assert_eq!(
        summary.edit,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: 14,
        }
    );
    assert_eq!(
        classify_shell_command("sed -i '' 's/a/b/g' foo.rs"),
        ToolCallClass::Edit
    );
    assert_eq!(classify_shell_command("cat > /tmp/pr.md << 'EOF'"), ToolCallClass::Edit);
}

#[test]
fn class_build_or_test_captures_bazel_and_checkleft_even_when_piped_to_tail() {
    let claude = format!(
        "{}{}{}{}",
        claude_call(
            "2026-07-29T16:52:00.000Z",
            "m1",
            "tu-bazel",
            "Bash",
            json!({"command": "bazel test --remote_download_outputs=minimal //tools/boss/engine/... 2>&1 | tail -n 50"})
        ),
        claude_result("2026-07-29T16:52:30.000Z", "tu-bazel", json!("PASS")),
        claude_call(
            "2026-07-29T16:52:31.000Z",
            "m2",
            "tu-lint",
            "Bash",
            json!({"command": "bin/checkleft run"})
        ),
        claude_result("2026-07-29T16:52:35.000Z", "tu-lint", json!("OK")),
    );
    let summary = tool_calls_of(&claude).expect("build/test");
    assert!(summary.shell_classes_approximate);
    assert_eq!(
        summary.build_or_test,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: 6,
        }
    );
    assert_eq!(
        classify_shell_command("env FOO=1 pytest tests/"),
        ToolCallClass::BuildOrTest
    );
    assert_eq!(classify_shell_command("npm run test"), ToolCallClass::BuildOrTest);
}

#[test]
fn class_poll_records_requested_yield_and_wall_clock_gap_for_codex_and_claude() {
    // Mirrors the recorded Codex p4_longrun rollout: a `wait` call with
    // `yield_time_ms: 30000`, a `tools.write_stdin` cell with a dynamic
    // `r.session_id` and `yield_time_ms: 30000`, and a direct `write_stdin`
    // call.
    let codex = format!(
        "{}{}{}{}{}{}{}",
        codex_usage_line(),
        codex_fn_call(
            "2026-07-29T16:52:40.204Z",
            "c-wait",
            "wait",
            json!({"cell_id": "1", "yield_time_ms": 30_000, "max_tokens": 2000})
        ),
        codex_output(
            "2026-07-29T16:52:57.643Z",
            "function_call_output",
            "c-wait",
            json!([
                {"type": "input_text", "text": "Script completed\nWall time 17.4 seconds\nOutput:\n"},
                {"type": "input_text", "text": "{\"session_id\":8467}"}
            ])
        ),
        codex_custom_call(
            "2026-07-29T16:53:00.616Z",
            "c-cell-poll",
            "exec",
            r#"const r = load("run"); const p = await tools.write_stdin({"session_id":r.session_id,"chars":"","yield_time_ms":30000,"max_output_tokens":2000}); text(JSON.stringify(p));"#
        ),
        codex_output(
            "2026-07-29T16:53:11.679Z",
            "custom_tool_call_output",
            "c-cell-poll",
            json!("Script running with cell ID 2\nWall time 11.0 seconds\nOutput:\n")
        ),
        codex_fn_call(
            "2026-07-29T16:53:14.000Z",
            "c-direct-stdin",
            "functions.write_stdin",
            json!({"session_id": 8467, "chars": "", "yield_time_ms": 15_000})
        ),
        codex_output(
            "2026-07-29T16:53:16.500Z",
            "function_call_output",
            "c-direct-stdin",
            json!("done")
        ),
    );
    let summary = tool_calls_of(&codex).expect("codex polls");
    assert!(!summary.shell_classes_approximate, "structured polls are exact");
    assert_eq!(summary.poll.calls, 3);
    assert!(summary.poll.result_bytes > 0);
    assert_eq!(summary.poll_requested_yield_ms, Some(30_000 + 30_000 + 15_000));
    assert_eq!(
        summary.poll_wall_gap_ms,
        Some(17_439 + 11_063 + 2_500),
        "wall-clock gap sums elapsed milliseconds between each poll call and output"
    );

    // Claude TaskOutput / Monitor polls also record yield timeout and wall-clock gap.
    let claude = format!(
        "{}{}{}{}",
        claude_call(
            "2026-07-29T16:54:00.000Z",
            "m1",
            "tu-poll-1",
            "TaskOutput",
            json!({"task_id": "t1", "block": true, "timeout": 30_000})
        ),
        claude_result("2026-07-29T16:54:04.250Z", "tu-poll-1", json!("still running")),
        claude_call(
            "2026-07-29T16:54:05.000Z",
            "m2",
            "tu-poll-2",
            "Monitor",
            json!({"command": "tail -f /tmp/log", "timeout_ms": 60_000})
        ),
        claude_result("2026-07-29T16:54:15.000Z", "tu-poll-2", json!("finished")),
    );
    let summary = tool_calls_of(&claude).expect("claude polls");
    assert_eq!(summary.poll.calls, 2);
    assert_eq!(
        summary.poll.result_bytes,
        ("still running".len() + "finished".len()) as i64
    );
    assert_eq!(summary.poll_requested_yield_ms, Some(90_000));
    assert_eq!(summary.poll_wall_gap_ms, Some(14_250));
    assert_eq!(
        classify_shell_command("tmux capture-pane -t %1 -p"),
        ToolCallClass::Poll
    );
}

#[test]
fn class_poll_falls_back_to_codex_wall_time_header_when_timestamps_are_absent() {
    let codex = format!(
        "{}{}\n{}\n",
        codex_usage_line(),
        json!({
            "type": "response_item",
            "payload": {"type": "function_call", "call_id": "c-w", "name": "wait", "arguments": r#"{"cell_id":"1","yield_time_ms":30000}"#}
        }),
        json!({
            "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "c-w", "output": "Script completed\nWall time 12.5 seconds\nOutput:\nok"}
        }),
    );
    let summary = tool_calls_of(&codex).expect("poll with wall-time fallback");
    assert_eq!(summary.poll.calls, 1);
    assert_eq!(summary.poll_requested_yield_ms, Some(30_000));
    assert_eq!(summary.poll_wall_gap_ms, Some(12_500));
}

#[test]
fn class_wait_captures_sleep_loops_shell_wait_and_codex_wait_agent() {
    let claude = format!(
        "{}{}",
        claude_call(
            "2026-07-29T16:52:00.000Z",
            "m1",
            "tu-sleep",
            "Bash",
            json!({"command": "sh -c 'for i in 1 2 3; do echo tick; sleep 5; done'"})
        ),
        claude_result("2026-07-29T16:52:15.000Z", "tu-sleep", json!("tick\n")),
    );
    let summary = tool_calls_of(&claude).expect("claude wait");
    assert_eq!(
        summary.wait,
        ToolCallClassSummary {
            calls: 1,
            result_bytes: 5,
        }
    );
    assert_eq!(summary.poll_requested_yield_ms, None);
    assert_eq!(summary.poll_wall_gap_ms, None);

    let codex = format!(
        "{}{}{}",
        codex_usage_line(),
        codex_fn_call(
            "2026-07-29T16:52:10.000Z",
            "c-wa",
            "wait_agent",
            json!({"id": "agent-1"})
        ),
        codex_output(
            "2026-07-29T16:52:20.000Z",
            "function_call_output",
            "c-wa",
            json!("done")
        ),
    );
    let summary = tool_calls_of(&codex).expect("codex wait_agent");
    assert_eq!(summary.wait.calls, 1);
    assert_eq!(summary.wait.result_bytes, 4);
    assert_eq!(classify_shell_command("sleep 30"), ToolCallClass::Wait);
    assert_eq!(classify_shell_command("wait %1"), ToolCallClass::Wait);
}

#[test]
fn class_ci_watch_captures_gh_pr_checks_and_run_watch_above_sleep() {
    let claude = format!(
        "{}{}{}{}",
        claude_call(
            "2026-07-29T16:52:00.000Z",
            "m1",
            "tu-ci-1",
            "Bash",
            json!({"command": "sleep 10 && gh -R spinyfin/mono pr checks 1234 --watch"})
        ),
        claude_result("2026-07-29T16:52:40.000Z", "tu-ci-1", json!("all green")),
        claude_call(
            "2026-07-29T16:52:41.000Z",
            "m2",
            "tu-ci-2",
            "Bash",
            json!({"command": "gh run watch 98765"})
        ),
        claude_result("2026-07-29T16:52:50.000Z", "tu-ci-2", json!("ok")),
    );
    let summary = tool_calls_of(&claude).expect("ci watch");
    assert_eq!(
        summary.ci_watch,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: ("all green".len() + "ok".len()) as i64,
        }
    );
    assert_eq!(summary.wait.calls, 0, "CI watch loop counts as ci_watch, not wait");
    assert_eq!(classify_shell_command("gh run view 42"), ToolCallClass::CiWatch);
    assert_eq!(classify_shell_command("bk build watch 42"), ToolCallClass::CiWatch);
}

#[test]
fn class_other_captures_vcs_writes_boss_cli_and_unclassified_tools() {
    let claude = format!(
        "{}{}{}{}",
        claude_call(
            "2026-07-29T16:52:00.000Z",
            "m1",
            "tu-agent",
            "Agent",
            json!({"prompt": "locate foo"})
        ),
        claude_result("2026-07-29T16:52:05.000Z", "tu-agent", json!("found in bar.rs")),
        claude_call(
            "2026-07-29T16:52:06.000Z",
            "m2",
            "tu-jj",
            "Bash",
            json!({"command": "jj describe -m 'Add classes' && \"$CUBE_BIN\" pr create --branch b"})
        ),
        claude_result("2026-07-29T16:52:08.000Z", "tu-jj", json!("https://example/pull/1")),
    );
    let summary = tool_calls_of(&claude).expect("other");
    assert_eq!(
        summary.other,
        ToolCallClassSummary {
            calls: 2,
            result_bytes: ("found in bar.rs".len() + "https://example/pull/1".len()) as i64,
        }
    );
    // Quoted keywords inside arguments must never trigger false matches.
    assert_eq!(
        classify_shell_command(r#"echo "sleep 30 | bazel test""#),
        ToolCallClass::Other
    );
    assert_eq!(
        classify_shell_command(r#""$BOSS_BIN" pr status --json"#),
        ToolCallClass::Other
    );
}

// ── NULL for drivers without captured tool calls & subagent folding ───────

#[test]
fn grok_transcripts_leave_tool_calls_null() {
    assert_eq!(tool_calls_of(GROK), None, "Grok transcript carries no tool calls");
}

#[test]
fn antigravity_steps_record_calls_and_pair_results_by_position() {
    let calls = tool_calls_of(AGY).unwrap();
    assert_eq!(calls.total_calls(), 2);
    assert!(calls.shell_classes_approximate);
    let results: i64 = AGY
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["type"] == "GENERIC")
        .map(|row| row["content"].as_str().unwrap().len() as i64)
        .sum();
    assert_eq!(calls.class(ToolCallClass::Other).result_bytes, results);
}

#[test]
fn antigravity_tools_map_to_the_shared_classes() {
    use super::tool_classes::classify_agy_tool;
    for (name, args, class) in [
        ("read_file", json!({"Path": "a"}), ToolCallClass::FileRead),
        ("view_file", json!({"AbsolutePath": "a"}), ToolCallClass::FileRead),
        ("grep", json!({}), ToolCallClass::Search),
        ("edit_file", json!({}), ToolCallClass::Edit),
        ("manage_task", json!({"Action": "list"}), ToolCallClass::Poll),
        (
            "run_command",
            json!({"CommandLine": "gh pr checks 1 --watch"}),
            ToolCallClass::CiWatch,
        ),
        ("unheard_of", json!({}), ToolCallClass::Other),
    ] {
        assert_eq!(classify_agy_tool(name, &args).0, class, "{name}");
    }
}

#[test]
fn synthetic_only_and_duration_only_transcripts_leave_tool_calls_null() {
    let synthetic = r#"{"type":"assistant","message":{"id":"s","model":"<synthetic>","usage":{"input_tokens":0}}}"#;
    assert_eq!(tool_calls_of(synthetic), None);
    let duration_only = r#"{"type":"system","subtype":"turn_duration","durationMs":100}"#;
    assert_eq!(tool_calls_of(duration_only), None);
}

#[tokio::test]
async fn claude_subagent_tool_calls_fold_into_run_totals_and_persist_to_usage_records() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "tool classes");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();

    let parent = dir.path().join("sess.jsonl");
    let subagents = dir.path().join("sess").join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    std::fs::write(
        &parent,
        format!(
            "{}{}{}{}",
            claude_call(
                "2026-07-29T16:52:00.000Z",
                "p1",
                "tu-p1",
                "Read",
                json!({"file_path": "/a.rs"})
            ),
            claude_result("2026-07-29T16:52:01.000Z", "tu-p1", json!("parent-body")),
            claude_call(
                "2026-07-29T16:52:02.000Z",
                "p2",
                "tu-agent",
                "Agent",
                json!({"prompt": "search"})
            ),
            claude_result("2026-07-29T16:52:05.000Z", "tu-agent", json!("summary")),
        ),
    )
    .unwrap();
    std::fs::write(
        subagents.join("agent-a.jsonl"),
        format!(
            "{}{}",
            claude_call(
                "2026-07-29T16:52:03.000Z",
                "s1",
                "tu-s1",
                "Grep",
                json!({"pattern": "x"})
            ),
            claude_result("2026-07-29T16:52:04.000Z", "tu-s1", json!("sub-hit")),
        ),
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &parent, None)
        .await
        .unwrap();

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let stored: RunToolCalls = serde_json::from_str(
        records.runs[0]
            .tool_calls_json
            .as_deref()
            .expect("tool_calls_json persisted"),
    )
    .unwrap();
    assert_eq!(stored.file_read.calls, 1);
    assert_eq!(stored.file_read.result_bytes, "parent-body".len() as i64);
    assert_eq!(stored.search.calls, 1);
    assert_eq!(stored.search.result_bytes, "sub-hit".len() as i64);
    assert_eq!(stored.other.calls, 1);
    assert_eq!(stored.other.result_bytes, "summary".len() as i64);

    // The window report reads the same summary and attributes every round.
    let window = db.cost_records_for_window(0, i64::MAX).unwrap();
    let report = crate::cost_report::build_window_cost_report(0, i64::MAX, &window, false, 0);
    assert_eq!(report.by_tool_class.runs_attributed, 1);
    assert_eq!(report.by_tool_class.total_tokens(), report.overall.total_tokens);

    // Restart replay produces the exact same JSON counts.
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &parent, None)
        .await
        .unwrap();
    let replayed: RunToolCalls = serde_json::from_str(
        db.usage_records_for_window(0, i64::MAX).unwrap().runs[0]
            .tool_calls_json
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replayed, stored);
}

#[tokio::test]
async fn codex_tool_calls_persist_without_usage_or_duration_records() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "codex tool calls only");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("running")
            .build(),
    )
    .unwrap();

    let rollout = dir.path().join("rollout-interrupted.jsonl");
    std::fs::write(
        &rollout,
        format!(
            "{}{}{}{}",
            codex_fn_call(
                "2026-07-29T16:52:10.000Z",
                "c1",
                "exec_command",
                json!({"cmd": "rg -n foo src"})
            ),
            codex_output(
                "2026-07-29T16:52:11.000Z",
                "function_call_output",
                "c1",
                json!("src/lib.rs:1:foo")
            ),
            codex_custom_call(
                "2026-07-29T16:52:12.000Z",
                "c2",
                "apply_patch",
                "*** Begin Patch\n*** End Patch"
            ),
            codex_output(
                "2026-07-29T16:52:13.000Z",
                "custom_tool_call_output",
                "c2",
                json!("Success")
            ),
        ),
    )
    .unwrap();

    let capture = RunCostCapture::new();
    let persisted = capture
        .capture_and_persist(&db, &execution.id, &rollout, None)
        .await
        .unwrap();
    assert!(persisted);

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.runs.len(), 1);
    let run = &records.runs[0];
    assert_eq!(run.input_tokens, None);
    assert_eq!(run.output_tokens, None);
    assert_eq!(run.rounds, None);
    assert_eq!(run.agent_active_ms, None);
    let stored: RunToolCalls = serde_json::from_str(
        run.tool_calls_json
            .as_deref()
            .expect("tool_calls_json persisted even without usage records"),
    )
    .unwrap();
    assert_eq!(stored.search.calls, 1);
    assert_eq!(stored.search.result_bytes, "src/lib.rs:1:foo".len() as i64);
    assert_eq!(stored.edit.calls, 1);
    assert_eq!(stored.edit.result_bytes, "Success".len() as i64);
}

#[test]
fn codex_argv_array_shell_commands_preserve_quoting_and_bash_lc_wrappers() {
    let codex = format!(
        "{}{}{}{}{}{}{}",
        codex_usage_line(),
        codex_fn_call(
            "2026-07-29T16:52:00.000Z",
            "c-ci",
            "shell",
            json!({"command": ["bash", "-lc", "gh pr checks 1"]})
        ),
        codex_output("2026-07-29T16:52:02.000Z", "function_call_output", "c-ci", json!("ok")),
        codex_fn_call(
            "2026-07-29T16:52:03.000Z",
            "c-poll",
            "shell_command",
            json!({"command": ["bash", "-lc", "tmux capture-pane -t %1 -p"]})
        ),
        codex_output(
            "2026-07-29T16:52:04.000Z",
            "function_call_output",
            "c-poll",
            json!("pane")
        ),
        codex_fn_call(
            "2026-07-29T16:52:05.000Z",
            "c-echo",
            "shell",
            json!({"command": ["echo", "sleep 30 | bazel test //x"]})
        ),
        codex_output(
            "2026-07-29T16:52:06.000Z",
            "function_call_output",
            "c-echo",
            json!("echoed")
        ),
    );
    let summary = tool_calls_of(&codex).expect("codex argv shell calls");
    assert!(summary.shell_classes_approximate);
    assert_eq!(summary.ci_watch.calls, 1);
    assert_eq!(summary.poll.calls, 1);
    assert_eq!(summary.other.calls, 1);
    assert_eq!(summary.build_or_test.calls, 0);
}

#[test]
fn heredoc_bodies_are_not_classified_as_shell_commands() {
    let heredoc_write = "cat > /tmp/pr.md <<'EOF'\nbazel test //x\nit's a note with an apostrophe\nEOF\n";
    assert_eq!(classify_shell_command(heredoc_write), ToolCallClass::Edit);

    let tab_stripped_heredoc = "cat > /tmp/pr.md <<-'END'\n\tgh pr checks 123\n\tEND\n";
    assert_eq!(classify_shell_command(tab_stripped_heredoc), ToolCallClass::Edit);
}

#[test]
fn wait_wall_time_is_observed_not_inferred_from_requested_sleep() {
    let transcript = format!(
        "{}{}{}",
        claude_call(
            "2026-07-29T16:52:00Z",
            "msg-wait",
            "wait",
            "Bash",
            json!({"command": "sleep 30"})
        ),
        claude_result("2026-07-29T16:52:05Z", "wait", json!("interrupted")),
        claude_call(
            "2026-07-29T16:53:00Z",
            "msg-unfinished",
            "unfinished",
            "Bash",
            json!({"command": "sleep 60"})
        ),
    );
    let summary = tool_calls_of(&transcript).unwrap();
    assert_eq!(summary.wait.calls, 2);
    assert_eq!(summary.wait_wall_gap_ms, Some(5_000));
    assert_eq!(summary.poll_wall_gap_ms, None);
    let missing = tool_calls_of(&claude_call("", "msg", "wait", "Bash", json!({"command": "sleep 30"}))).unwrap();
    assert_eq!(missing.wait_wall_gap_ms, None);
    let legacy = RunToolCalls::decode_json(r#"{"wait":{"calls":1,"result_bytes":0}}"#).unwrap();
    assert_eq!(legacy.wait_wall_gap_ms, None);
}
