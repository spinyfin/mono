//! Reuse rollout call/session correlation across turn boundaries for display.
use super::rollout_calls::{
    CommandOutputKind, MAX_TRACKED_TRANSCRIPT_TOOL_CALLS, OutputDisposition, RolloutCallTracker, command_output_kind,
};
use boss_engine_codex_rollout::{
    batch::{Status, printed_blocks},
    cell::{CellOutcome, parse_cell_output, payload_reports_exit_code, payload_session_id, write_stdin_session_id},
    flatten_tool_output_text,
};
use serde_json::Value;
use std::collections::HashMap;

pub(crate) struct BackgroundTasks {
    calls: RolloutCallTracker,
    running: HashMap<String, i64>,
    direct_calls: HashMap<String, Option<String>>,
    direct_sessions: HashMap<String, i64>,
}

impl Default for BackgroundTasks {
    fn default() -> Self {
        Self {
            calls: RolloutCallTracker::with_capacity(MAX_TRACKED_TRANSCRIPT_TOOL_CALLS, "native background tasks"),
            running: HashMap::new(),
            direct_calls: HashMap::new(),
            direct_sessions: HashMap::new(),
        }
    }
}

impl BackgroundTasks {
    pub(crate) fn running_launches(&self) -> impl Iterator<Item = (String, i64, bool)> + '_ {
        self.running
            .iter()
            .map(|(id, epoch)| (format!("codex:{id}"), *epoch, false))
            .chain(
                self.direct_sessions
                    .iter()
                    .map(|(id, epoch)| (format!("codex-session:{id}"), *epoch, false)),
            )
    }

    pub(crate) fn apply_row(&mut self, raw: &Value, now: i64) {
        if raw["type"] != "response_item" {
            return;
        }
        let Some(payload) = raw["payload"].as_object() else {
            return;
        };
        let Some(kind) = payload.get("type").and_then(Value::as_str) else {
            return;
        };
        if let Some((id, call)) = super::progress::canonical_rollout_tool_call(kind, payload) {
            if call.tool_input.get("command").is_some() || write_stdin_session_id(&call.tool_input).is_some() {
                self.direct_calls
                    .insert(id.clone(), write_stdin_session_id(&call.tool_input));
            }
            let _ = self.calls.observe_call(&id, call);
            self.direct_calls.retain(|id, _| self.calls.contains_call(id));
        } else if matches!(kind, "function_call_output" | "custom_tool_call_output")
            && let Some(id) = payload.get("call_id").and_then(Value::as_str)
            && let Some(output) = payload.get("output")
        {
            let epoch = raw["timestamp"]
                .as_str()
                .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch)
                .unwrap_or(now);
            self.observe_direct_output(id, output, epoch);
            let result = self.calls.observe_output(id, output);
            let has_running_batch = self
                .calls
                .last_call_id
                .as_deref()
                .is_some_and(|origin| self.calls.has_running_batch_sessions(origin));
            if (matches!(result, Ok(OutputDisposition::StillRunning { .. })) || has_running_batch)
                && let Some(origin) = &self.calls.last_call_id
            {
                self.running.entry(origin.clone()).or_insert(epoch);
            }
            self.running.retain(|id, _| self.calls.contains_call(id));
        }
    }
    fn observe_direct_output(&mut self, call_id: &str, output: &Value, now: i64) {
        let polled_session = self.direct_calls.remove(call_id);
        let text = flatten_tool_output_text(output);
        if let Some(cell) = parse_cell_output(&text) {
            if matches!(cell.outcome, CellOutcome::Completed) {
                if let Some((plan, fallback, already_printed)) = self.calls.poll_plan_for_output(call_id) {
                    let printed: Vec<String> = already_printed.into_iter().chain(printed_blocks(output)).collect();
                    let fallback = fallback
                        .as_ref()
                        .or_else(|| polled_session.as_ref().and_then(Option::as_ref))
                        .filter(|_| plan.calls.len() == 1);
                    for reading in plan.readings(&printed) {
                        if matches!(reading.status, Status::Exited(_))
                            && let Some(session) = reading.session_id.as_ref().or(fallback)
                        {
                            self.direct_sessions.remove(session);
                        }
                    }
                } else if payload_reports_exit_code(&cell.payload)
                    && let Some(session) = payload_session_id(&cell.payload).or_else(|| polled_session.flatten())
                {
                    self.direct_sessions.remove(&session);
                }
            }
            return;
        }
        let Some(polled_session) = polled_session else {
            return;
        };
        let header = text.split_once("\nOutput:").map_or(text.as_str(), |(header, _)| header);
        let session = payload_session_id(&output.to_string())
            .or_else(|| payload_session_id(&text))
            .or_else(|| {
                header.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("Process running with session ID ")
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
            })
            .or(polled_session);
        let Some(session) = session else { return };
        match command_output_kind(output) {
            CommandOutputKind::Running => {
                self.direct_sessions.entry(session).or_insert(now);
            }
            CommandOutputKind::Terminal => {
                self.direct_sessions.remove(&session);
            }
            CommandOutputKind::Unconfirmed => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn background_cell_survives_stop_and_closes_on_correlated_exit() {
        let mut tasks = BackgroundTasks::default();
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"functions.exec","call_id":"launch","input":"text(await tools.exec_command({cmd: 'sleep 900'}));"}}), 100);
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"launch","output":"Script running with cell ID 1\nWall time 1 seconds\nOutput:\n"}}), 100);
        assert_eq!(tasks.running_launches().next().unwrap().1, 100);
        tasks.apply_row(&json!({"type":"event_msg","payload":{"type":"task_complete"}}), 101);
        assert!(tasks.running_launches().next().is_some());
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"function_call","name":"functions.wait","call_id":"poll","arguments":"{\"cell_id\":\"1\"}"}}), 1000);
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"poll","output":"Script completed\nWall time 1 seconds\nOutput:\n{\"exit_code\":0,\"output\":\"done\"}"}}), 1000);
        assert!(tasks.running_launches().next().is_none());
    }
    #[test]
    fn background_direct_session_survives_stop_and_ignores_stdout_status() {
        let mut tasks = BackgroundTasks::default();
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"function_call","name":"functions.exec_command","call_id":"launch","arguments":"{\"cmd\":\"sleep 900\"}"}}), 100);
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"launch","output":"Process running with session ID 42\nOutput:\nProcess exited with code 0"}}), 100);
        assert!(tasks.running_launches().next().is_some());
        tasks.apply_row(&json!({"type":"event_msg","payload":{"type":"task_complete"}}), 101);
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"function_call","name":"functions.write_stdin","call_id":"poll","arguments":"{\"session_id\":42}"}}), 1000);
        tasks.apply_row(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"poll","output":"Process exited with code 0\nOutput:\nProcess running with session ID 42"}}), 1000);
        assert!(tasks.running_launches().next().is_none());
    }

    #[test]
    fn partial_batch_keeps_running_sibling_until_terminal_poll() {
        let mut tasks = BackgroundTasks::default();
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call",
                    "name": "functions.exec",
                    "call_id": "batch",
                    "input": "text(await tools.exec_command({cmd: 'echo done'}));\ntext(await tools.exec_command({cmd: 'sleep 900'}));"
                }
            }),
            100,
        );
        // First command exited, sibling session 77 is still running.
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call_output",
                    "call_id": "batch",
                    "output": [
                        {"type": "input_text", "text": "Script completed\nWall time 1 seconds\nOutput:\n{\"exit_code\":0,\"output\":\"done\"}"},
                        {"type": "input_text", "text": "{\"session_id\":77,\"output\":\"still running\"}"}
                    ]
                }
            }),
            100,
        );
        assert!(
            tasks.running_launches().next().is_some(),
            "running sibling in partially completed batch must stay tracked"
        );
        // Stop (task_complete) does not clear the running sibling.
        tasks.apply_row(&json!({"type":"event_msg","payload":{"type":"task_complete"}}), 101);
        assert!(tasks.running_launches().next().is_some());
        // Terminal poll clears the sibling.
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "functions.write_stdin",
                    "call_id": "poll77",
                    "arguments": "{\"session_id\":77}"
                }
            }),
            200,
        );
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "poll77",
                    "output": "Process exited with code 0\nOutput:\nfinished"
                }
            }),
            200,
        );
        assert!(tasks.running_launches().next().is_none());
    }

    #[test]
    fn direct_session_cleared_by_code_mode_terminal_poll() {
        let mut tasks = BackgroundTasks::default();
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "functions.exec_command",
                    "call_id": "launch",
                    "arguments": "{\"cmd\":\"sleep 900\"}"
                }
            }),
            100,
        );
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "launch",
                    "output": "Process running with session ID 42\nOutput:\n"
                }
            }),
            100,
        );
        assert!(tasks.running_launches().next().is_some());
        // Polled through code mode; non-terminal running chunk keeps it open.
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call",
                    "name": "functions.exec",
                    "call_id": "poll_running",
                    "input": "text(await tools.write_stdin({session_id: 42}));"
                }
            }),
            150,
        );
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call_output",
                    "call_id": "poll_running",
                    "output": "Script completed\nWall time 1 seconds\nOutput:\n{\"session_id\":42,\"output\":\"ticking\"}"
                }
            }),
            150,
        );
        assert!(tasks.running_launches().next().is_some());
        // Terminal code-mode poll clears the direct session.
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call",
                    "name": "functions.exec",
                    "call_id": "poll_done",
                    "input": "text(await tools.write_stdin({session_id: 42}));"
                }
            }),
            200,
        );
        tasks.apply_row(
            &json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call_output",
                    "call_id": "poll_done",
                    "output": "Script completed\nWall time 1 seconds\nOutput:\n{\"exit_code\":0,\"output\":\"done\"}"
                }
            }),
            200,
        );
        assert!(tasks.running_launches().next().is_none());
    }
}
