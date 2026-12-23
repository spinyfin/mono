use serde_json::{Map, Value, json};

use super::*;

const HEADER: &str = "Script completed\nWall time 2.0 seconds\nOutput:\n";
const BOTH: &str = "bazel test //a\nbazel test //b";

const CALLS: &str = r#"const results = await Promise.all([
  tools.exec_command({cmd: "bazel test //a"}), tools.exec_command({cmd: "bazel test //b"}),
]);
"#;
const SETTLED_CALLS: &str = r#"const results = await Promise.allSettled([
  tools.exec_command({cmd: "bazel test //a"}), tools.exec_command({cmd: "bazel test //b"}),
]);
"#;

fn two_blocks() -> String {
    format!("{CALLS}for (const result of results) text(result);")
}

fn all_settled() -> String {
    format!("{SETTLED_CALLS}text(JSON.stringify(results));")
}

fn rollout_call(item_type: &str, payload: Value) -> RolloutToolCall {
    let payload: Map<String, Value> = serde_json::from_value(payload).unwrap();
    let canonical = boss_engine_codex_rollout::canonical_rollout_tool_call(item_type, &payload).unwrap();
    RolloutToolCall {
        tool_name: canonical.tool_name,
        tool_input: canonical.tool_input,
        issues_command: canonical.issues_command,
        open_poll: None,
        poll_printed: Vec::new(),
        multi_origin_poll: false,
        batch: canonical.cell_plan.map(|plan| match plan {
            boss_engine_codex_rollout::batch::CellScriptPlan::Planned(plan) => batch::CallBatch::from_plan(plan),
            boss_engine_codex_rollout::batch::CellScriptPlan::UnplannedMultiCommand => {
                batch::CallBatch::UnplannedCommands
            }
        }),
    }
}

fn exec_cell(call_id: &str, script: &str) -> RolloutToolCall {
    rollout_call(
        "custom_tool_call",
        json!({"type": "custom_tool_call", "name": "exec", "call_id": call_id, "input": script}),
    )
}

fn function_call(name: &str, call_id: &str, arguments: Value) -> RolloutToolCall {
    rollout_call(
        "function_call",
        json!({"type": "function_call", "name": name, "call_id": call_id, "arguments": arguments.to_string()}),
    )
}

fn completed_blocks(texts: &[String]) -> Value {
    std::iter::once(HEADER.to_owned())
        .chain(texts.iter().cloned())
        .map(|text| json!({"type": "input_text", "text": text}))
        .collect()
}

fn yielded(cell_id: &str) -> Value {
    json!([{"type": "input_text", "text":
        format!("Script running with cell ID {cell_id}\nWall time 10.0 seconds\nOutput:\n")}])
}

fn exited(code: i64) -> String {
    json!({"chunk_id": "c", "wall_time_seconds": 1.0, "exit_code": code, "output": ""}).to_string()
}

fn running(session_id: u64) -> String {
    json!({"chunk_id": "c", "wall_time_seconds": 1.0, "session_id": session_id, "output": ""}).to_string()
}

fn settled(values: &[&str]) -> String {
    let items: Vec<Value> = values
        .iter()
        .map(|value| json!({"status": "fulfilled", "value": serde_json::from_str::<Value>(value).unwrap()}))
        .collect();
    Value::Array(items).to_string()
}

/// Issue `script` as call `run` and feed it one completed output.
fn observe(script: &str, blocks: &[String]) -> (RolloutCallTracker, OutputDisposition) {
    let mut tracker = RolloutCallTracker::default();
    tracker.observe_call("run", exec_cell("run", script)).unwrap();
    let disposition = tracker.observe_output("run", &completed_blocks(blocks)).unwrap();
    (tracker, disposition)
}

/// Issue a call and feed its output in one step.
fn step(tracker: &mut RolloutCallTracker, call_id: &str, call: RolloutToolCall, output: Value) -> OutputDisposition {
    tracker.observe_call(call_id, call).unwrap();
    tracker.observe_output(call_id, &output).unwrap()
}

fn response(disposition: &OutputDisposition) -> Value {
    match disposition {
        OutputDisposition::Completed(call) => call.batch_response().expect("a batch response"),
        other => panic!("not completed: {other:?}"),
    }
}

fn open_commands(tracker: &mut RolloutCallTracker) -> Vec<String> {
    tracker
        .drain_open_calls()
        .iter()
        .filter_map(abandoned_call_display)
        .collect()
}

#[test]
fn separate_result_blocks_complete_the_batch() {
    let (mut tracker, disposition) = observe(&two_blocks(), &[exited(0), exited(0)]);
    assert_eq!(response(&disposition)["exit_code"], 0);
    assert!(open_commands(&mut tracker).is_empty());
}

#[test]
fn concatenated_results_in_one_string_complete_the_batch() {
    let mut tracker = RolloutCallTracker::default();
    let output = Value::String(format!("{HEADER}{}\n{}", exited(0), exited(0)));
    let disposition = step(&mut tracker, "run", exec_cell("run", &two_blocks()), output);
    assert!(matches!(disposition, OutputDisposition::Completed(_)));
}

#[test]
fn all_settled_wrappers_complete_the_batch() {
    let blocks = [settled(&[&exited(0), &exited(0)])];
    let (mut tracker, disposition) = observe(&all_settled(), &blocks);
    assert_eq!(response(&disposition)["exit_code"], 0);
    assert!(open_commands(&mut tracker).is_empty());
}

#[test]
fn a_nonzero_exit_completes_the_command_and_is_reported_as_an_error() {
    // The failure is first, so the last block's own code is zero.
    let (mut tracker, disposition) = observe(&two_blocks(), &[exited(3), exited(0)]);
    let response = response(&disposition);
    assert_eq!(response["exit_code"], 3);
    assert!(cell_aware_tool_output(&response).is_error);
    assert!(open_commands(&mut tracker).is_empty());
}

/// One finished, one holding session 7. The finished result is reported even
/// though the sibling keeps the batch open.
fn one_still_running() -> RolloutCallTracker {
    let (tracker, disposition) = observe(&two_blocks(), &[exited(0), running(7)]);
    assert!(matches!(disposition, OutputDisposition::UnconfirmedResult(_)));
    tracker
}

#[test]
fn a_finished_command_does_not_complete_its_running_sibling() {
    assert_eq!(open_commands(&mut one_still_running()), ["bazel test //b"]);
}

#[test]
fn finished_output_is_reported_while_a_sibling_is_still_running() {
    let (mut tracker, disposition) = observe(&two_blocks(), &[exited(0), running(7)]);
    let OutputDisposition::UnconfirmedResult(call) = &disposition else {
        panic!("finished output was withheld: {disposition:?}");
    };
    let response = call.batch_response().expect("a batch response");
    assert!(
        response["output"]
            .as_str()
            .is_some_and(|output| output.contains(&exited(0))),
        "{response}"
    );
    assert_eq!(open_commands(&mut tracker), ["bazel test //b"]);
}

#[test]
fn the_running_command_finishes_on_a_direct_write_stdin_poll() {
    let mut tracker = one_still_running();
    let poll = function_call("write_stdin", "poll", json!({"session_id": 7, "chars": ""}));
    let output = Value::String("Chunk ID: a\nProcess exited with code 2\nOutput:\n".to_owned());
    let disposition = step(&mut tracker, "poll", poll, output);
    assert_eq!(response(&disposition)["exit_code"], 2);
    assert!(open_commands(&mut tracker).is_empty());
}

#[test]
fn the_running_command_finishes_on_a_polling_cell_that_yields_first() {
    let mut tracker = one_still_running();
    let script = r#"text(await tools.write_stdin({session_id: 7, chars: ""}));"#;
    let disposition = step(&mut tracker, "poll", exec_cell("poll", script), yielded("9"));
    assert!(matches!(disposition, OutputDisposition::StillRunning { .. }));
    let wait = function_call("wait", "w", json!({"cell_id": "9"}));
    let disposition = step(&mut tracker, "w", wait, completed_blocks(&[exited(0)]));
    assert_eq!(response(&disposition)["exit_code"], 0);
    assert!(open_commands(&mut tracker).is_empty());
}

#[test]
fn a_poll_that_has_not_seen_an_exit_leaves_the_command_open() {
    let mut tracker = one_still_running();
    let script = r#"text(await tools.write_stdin({session_id: 7, chars: ""}));"#;
    let disposition = step(
        &mut tracker,
        "poll",
        exec_cell("poll", script),
        completed_blocks(&[running(7)]),
    );
    assert!(matches!(disposition, OutputDisposition::StillRunning { .. }));
    assert_eq!(open_commands(&mut tracker), ["bazel test //b"]);
}

#[test]
fn a_batched_poll_finishes_each_session_on_its_own_result() {
    let (mut tracker, _) = observe(&two_blocks(), &[running(7), running(8)]);
    let script = r#"const polls = await Promise.all([
  tools.write_stdin({session_id: 7, chars: ""}), tools.write_stdin({session_id: 8, chars: ""})
]);
for (const poll of polls) text(poll);"#;
    let blocks = completed_blocks(&[exited(0), running(8)]);
    let disposition = step(&mut tracker, "poll", exec_cell("poll", script), blocks);
    assert!(matches!(disposition, OutputDisposition::UnconfirmedResult(_)));
    assert_eq!(open_commands(&mut tracker), ["bazel test //b"]);
}

#[test]
fn a_batched_poll_that_yields_is_still_tied_to_its_batch() {
    let (mut tracker, _) = observe(&two_blocks(), &[running(7), running(8)]);
    let script = r#"const polls = await Promise.all([
  tools.write_stdin({session_id: 7, chars: ""}), tools.write_stdin({session_id: 8, chars: ""})
]);
for (const poll of polls) text(poll);"#;
    let disposition = step(&mut tracker, "poll", exec_cell("poll", script), yielded("9"));
    assert!(matches!(disposition, OutputDisposition::StillRunning { .. }));
    let wait = function_call("wait", "w", json!({"cell_id": "9"}));
    let disposition = step(&mut tracker, "w", wait, completed_blocks(&[exited(0), exited(0)]));
    assert_eq!(response(&disposition)["exit_code"], 0);
}

#[test]
fn a_result_without_a_session_id_is_not_guessed_between_two_polled_sessions() {
    let (mut tracker, _) = observe(&two_blocks(), &[running(7), running(8)]);
    // Not a script the plan can read, and it names both sessions.
    let script = r#"const first = await tools.write_stdin({session_id: 7, chars: ""});
if (first) { text(await tools.write_stdin({session_id: 8, chars: ""})); }"#;
    let blocks = completed_blocks(&[exited(0)]);
    step(&mut tracker, "poll", exec_cell("poll", script), blocks);
    assert_eq!(open_commands(&mut tracker), [BOTH]);
}

#[test]
fn a_yielded_batch_cell_completes_on_its_wait() {
    let mut tracker = RolloutCallTracker::default();
    let disposition = step(&mut tracker, "run", exec_cell("run", &two_blocks()), yielded("3"));
    assert!(matches!(disposition, OutputDisposition::StillRunning { .. }));
    let wait = function_call("wait", "w", json!({"cell_id": "3"}));
    let disposition = step(&mut tracker, "w", wait, completed_blocks(&[exited(0), exited(0)]));
    assert_eq!(response(&disposition)["exit_code"], 0);
}

#[test]
fn a_missing_or_unmatched_result_leaves_its_command_open() {
    let rejected = format!(
        r#"[{{"status":"fulfilled","value":{}}},{{"status":"rejected","reason":"timed out"}}]"#,
        exited(0)
    );
    let cases = [
        (all_settled(), vec![rejected], "bazel test //b"),
        (
            two_blocks(),
            vec![
                exited(0),
                "Warning: truncated output (original token count: 9000)\n{\"exit_code\":0".to_owned(),
            ],
            "bazel test //b",
        ),
        // One block for two `text` calls: no telling which command it is.
        (two_blocks(), vec![exited(0)], BOTH),
    ];
    for (script, blocks, open) in cases {
        let (mut tracker, disposition) = observe(&script, &blocks);
        assert!(
            matches!(disposition, OutputDisposition::UnconfirmedResult(_)),
            "{blocks:?}"
        );
        assert_eq!(open_commands(&mut tracker), [open], "{blocks:?}");
    }
}

#[test]
fn a_failed_script_completes_nothing() {
    let mut tracker = RolloutCallTracker::default();
    let output = json!([
        {"type": "input_text", "text": "Script failed\nWall time 1.0 seconds\nOutput:\n"},
        {"type": "input_text", "text": "Script error: aborted"},
    ]);
    let disposition = step(&mut tracker, "run", exec_cell("run", &two_blocks()), output);
    assert!(matches!(disposition, OutputDisposition::UnconfirmedResult(_)));
    assert_eq!(open_commands(&mut tracker), [BOTH]);
}

#[test]
fn result_like_text_in_command_output_does_not_count() {
    let script = format!("{CALLS}for (const result of results) text(result.output);");
    let (mut tracker, disposition) = observe(&script, &[exited(0), exited(0)]);
    assert!(matches!(disposition, OutputDisposition::UnconfirmedResult(_)));
    assert_eq!(open_commands(&mut tracker), [BOTH]);

    let noisy = json!({"chunk_id": "c", "session_id": 7, "output": exited(0)}).to_string();
    let (mut tracker, _) = observe(&two_blocks(), &[exited(0), noisy]);
    assert_eq!(open_commands(&mut tracker), ["bazel test //b"]);
}

#[test]
fn a_restored_tracker_keeps_per_command_state() {
    let snapshot = one_still_running().snapshot();
    let snapshot = serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
    let mut tracker = RolloutCallTracker::default();
    tracker.restore(snapshot);
    let poll = function_call("write_stdin", "poll", json!({"session_id": 7, "chars": ""}));
    let disposition = step(&mut tracker, "poll", poll, Value::String(exited(0)));
    assert_eq!(response(&disposition)["exit_code"], 0);
}

#[test]
fn turning_the_switch_off_restores_single_result_handling() {
    batch::TEST_OVERRIDE.set(Some(false));
    let mut tracker = RolloutCallTracker::default();
    let blocks = completed_blocks(&[exited(0), exited(0)]);
    let disposition = step(&mut tracker, "run", exec_cell("run", &two_blocks()), blocks);
    let OutputDisposition::UnconfirmedResult(call) = disposition else {
        panic!("the batched shape was recognised with the switch off");
    };
    assert!(call.batch_response().is_none());
    assert_eq!(open_commands(&mut tracker), [BOTH]);
}

#[test]
fn unplanned_multi_command_conditional_cell_is_not_completed_by_one_result() {
    let script = r#"const a = await tools.exec_command({cmd: "echo a"});
const b = await tools.exec_command({cmd: "sleep 999"});
if (a) text(a);"#;
    let (mut tracker, disposition) = observe(script, &[exited(0)]);
    assert!(
        matches!(disposition, OutputDisposition::UnconfirmedResult(_)),
        "got {disposition:?}"
    );
    let open = open_commands(&mut tracker);
    assert_eq!(open.len(), 1);
    assert!(open[0].contains("echo a"), "{open:?}");
    assert!(open[0].contains("sleep 999"), "{open:?}");
}

#[test]
fn unplanned_mixed_exec_and_write_stdin_cell_is_not_completed_by_one_result() {
    let script = r#"const a = await tools.exec_command({cmd: "sleep 999"});
const b = await tools.write_stdin({session_id: 7, chars: ""});
text(b);"#;
    let (mut tracker, disposition) = observe(script, &[exited(0)]);
    assert!(
        matches!(disposition, OutputDisposition::UnconfirmedResult(_)),
        "got {disposition:?}"
    );
    assert_eq!(open_commands(&mut tracker), ["sleep 999"]);
}

#[test]
fn poll_spanning_two_batches_applies_only_the_result_it_printed() {
    let mut tracker = RolloutCallTracker::default();
    let script_a = r#"const results = await Promise.all([
  tools.exec_command({cmd: "cmd a1"}), tools.exec_command({cmd: "cmd a2"}),
]);
for (const result of results) text(result);"#;
    let script_b = r#"const results = await Promise.all([
  tools.exec_command({cmd: "cmd b1"}), tools.exec_command({cmd: "cmd b2"}),
]);
for (const result of results) text(result);"#;
    let disp_a = step(
        &mut tracker,
        "a",
        exec_cell("a", script_a),
        completed_blocks(&[running(7), running(8)]),
    );
    let disp_b = step(
        &mut tracker,
        "b",
        exec_cell("b", script_b),
        completed_blocks(&[running(9), running(10)]),
    );
    assert!(matches!(disp_a, OutputDisposition::StillRunning { .. }));
    assert!(matches!(disp_b, OutputDisposition::StillRunning { .. }));

    let poll = r#"const a = await tools.write_stdin({session_id: 7, chars: ""});
const b = await tools.write_stdin({session_id: 9, chars: ""});
text(a);"#;
    let disp_poll = step(
        &mut tracker,
        "poll",
        exec_cell("poll", poll),
        completed_blocks(&[exited(0)]),
    );
    assert!(
        matches!(disp_poll, OutputDisposition::UnconfirmedResult(_)),
        "got {disp_poll:?}"
    );
    assert_eq!(open_commands(&mut tracker), ["cmd a2", "cmd b1\ncmd b2"]);
}

#[test]
fn a_planned_poll_spanning_two_batches_closes_every_reported_command() {
    let mut tracker = RolloutCallTracker::default();
    let script_a = r#"const results = await Promise.all([
  tools.exec_command({cmd: "cmd a1"}), tools.exec_command({cmd: "cmd a2"}),
]);
for (const result of results) text(result);"#;
    let script_b = r#"const results = await Promise.all([
  tools.exec_command({cmd: "cmd b1"}), tools.exec_command({cmd: "cmd b2"}),
]);
for (const result of results) text(result);"#;
    step(
        &mut tracker,
        "a",
        exec_cell("a", script_a),
        completed_blocks(&[running(7), running(8)]),
    );
    step(
        &mut tracker,
        "b",
        exec_cell("b", script_b),
        completed_blocks(&[running(9), running(10)]),
    );

    let poll = r#"const a = await tools.write_stdin({session_id: 7, chars: ""});
const b = await tools.write_stdin({session_id: 8, chars: ""});
const c = await tools.write_stdin({session_id: 9, chars: ""});
const d = await tools.write_stdin({session_id: 10, chars: ""});
text(a); text(b); text(c); text(d);"#;
    let disp_poll = step(
        &mut tracker,
        "poll",
        exec_cell("poll", poll),
        completed_blocks(&[exited(0), exited(0), exited(0), exited(0)]),
    );
    assert!(
        matches!(disp_poll, OutputDisposition::UnconfirmedResult(_)),
        "got {disp_poll:?}"
    );
    assert!(open_commands(&mut tracker).is_empty());
}

#[test]
fn a_planned_poll_spanning_a_batch_and_a_single_command_closes_both() {
    let mut tracker = RolloutCallTracker::default();

    // An ordinary single command that yielded session 11.
    let single = r#"text(await tools.exec_command({cmd: "cmd single"}));"#;
    let disp = step(&mut tracker, "single", exec_cell("single", single), yielded("3"));
    assert!(matches!(disp, OutputDisposition::StillRunning { .. }));
    let wait = function_call("wait", "single-w", json!({"cell_id": "3"}));
    let disp = step(&mut tracker, "single-w", wait, completed_blocks(&[running(11)]));
    assert!(matches!(disp, OutputDisposition::StillRunning { .. }));

    // A batch with one finished command and one still on session 9.
    let disp = step(
        &mut tracker,
        "batch",
        exec_cell("batch", &two_blocks()),
        completed_blocks(&[exited(0), running(9)]),
    );
    assert!(matches!(disp, OutputDisposition::UnconfirmedResult(_)));

    let poll = r#"const a = await tools.write_stdin({session_id: 11, chars: ""});
const b = await tools.write_stdin({session_id: 9, chars: ""});
text(a); text(b);"#;
    let disp_poll = step(&mut tracker, "poll", exec_cell("poll", poll), yielded("9"));
    assert!(matches!(disp_poll, OutputDisposition::StillRunning { .. }));
    let wait = function_call("wait", "poll-w", json!({"cell_id": "9"}));
    let disp_poll = step(&mut tracker, "poll-w", wait, completed_blocks(&[exited(0), exited(0)]));
    assert!(
        matches!(disp_poll, OutputDisposition::UnconfirmedResult(_)),
        "got {disp_poll:?}"
    );
    assert!(open_commands(&mut tracker).is_empty());
}

#[test]
fn poll_spanning_a_batch_and_an_untracked_session_keeps_both_open() {
    let (mut tracker, _) = observe(&two_blocks(), &[running(7), running(8)]);
    let poll = r#"const polls = await Promise.all([
  tools.write_stdin({session_id: 7, chars: ""}),
  tools.write_stdin({session_id: 99, chars: ""}),
]);
for (const poll of polls) text(poll);"#;
    let disp = step(
        &mut tracker,
        "poll",
        exec_cell("poll", poll),
        completed_blocks(&[exited(0), running(99)]),
    );
    assert!(matches!(disp, OutputDisposition::UnconfirmedResult(_)), "got {disp:?}");
    assert_eq!(
        open_commands(&mut tracker),
        ["bazel test //b", "write_stdin session 99 (no terminal result observed)"]
    );
}

#[test]
fn unplanned_poll_with_conditional_stdout_projection_leaves_session_open() {
    let mut tracker = one_still_running();
    let script = r#"const r = await tools.write_stdin({session_id: 7, chars: ""});
if (r.output) text(r.output);"#;
    let disp = step(
        &mut tracker,
        "poll",
        exec_cell("poll", script),
        completed_blocks(&[exited(0)]),
    );
    assert!(matches!(disp, OutputDisposition::StillRunning { .. }), "got {disp:?}");
    assert_eq!(open_commands(&mut tracker), ["bazel test //b"]);
}

#[test]
fn repeated_wait_on_still_running_batch_cell_resolves() {
    let mut tracker = RolloutCallTracker::default();
    let disp = step(&mut tracker, "run", exec_cell("run", &two_blocks()), yielded("3"));
    assert!(matches!(disp, OutputDisposition::StillRunning { cell_id: Some(ref id) } if id == "3"));

    // First wait returns Script completed with one command still running.
    let wait1 = function_call("wait", "w1", json!({"cell_id": "3"}));
    let disp = step(&mut tracker, "w1", wait1, completed_blocks(&[exited(0), running(7)]));
    assert!(matches!(disp, OutputDisposition::UnconfirmedResult(_)));

    // Second wait on the same cell id resolves instead of UnresolvableWait.
    let wait2 = function_call("wait", "w2", json!({"cell_id": "3"}));
    let disp = step(&mut tracker, "w2", wait2, completed_blocks(&[exited(0), running(7)]));
    assert!(matches!(disp, OutputDisposition::StillRunning { cell_id: Some(ref id) } if id == "3"));
    assert_eq!(open_commands(&mut tracker), ["bazel test //b"]);
}

#[test]
fn repeated_wait_on_still_running_batch_poll_cell_resolves() {
    let mut tracker = one_still_running();
    let script = r#"text(await tools.write_stdin({session_id: 7, chars: ""}));"#;
    let disp = step(&mut tracker, "poll", exec_cell("poll", script), yielded("9"));
    assert!(matches!(disp, OutputDisposition::StillRunning { cell_id: Some(ref id) } if id == "9"));

    let wait1 = function_call("wait", "w1", json!({"cell_id": "9"}));
    let disp = step(&mut tracker, "w1", wait1, completed_blocks(&[running(7)]));
    assert!(matches!(disp, OutputDisposition::StillRunning { cell_id: Some(ref id) } if id == "9"));

    let wait2 = function_call("wait", "w2", json!({"cell_id": "9"}));
    let disp = step(&mut tracker, "w2", wait2, completed_blocks(&[exited(0)]));
    assert_eq!(response(&disp)["exit_code"], 0);
    assert!(open_commands(&mut tracker).is_empty());
}
