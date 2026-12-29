//! Native background-task lifecycles. Assistant text is never a task signal.
//!
//! Claude records Bash's `backgroundTaskId`, Monitor's `taskId`, and async
//! Agent/Task launches (`isAsync` / `status: "async_launched"` with `agentId`
//! or `tool_use_id`), and clears them on terminal `toolUseResult.task`,
//! `TaskStop`, or `<task-notification>` records independently of whether
//! another model turn starts. An unfollowable Claude background launch sets
//! `has_untracked_launch` so probes report indeterminate rather than zero.
//! Codex records yielded command results and later correlated results.
//! Antigravity has its own RUNNING/completion rows. Other harnesses do not
//! currently expose a background-task lifecycle here; absence of evidence is
//! not a human ask.

use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BackgroundTaskHarness {
    #[default]
    Antigravity,
    Claude,
    Codex,
}

#[derive(Default)]
struct ClaudeBackgroundTasks {
    running: HashMap<String, i64>,
    /// Secondary ids (e.g. `tool_use_id`) mapped to the primary tracked task id.
    aliases: HashMap<String, String>,
    /// Set when a background launch lacks any trackable identifier so probes
    /// stay indeterminate rather than reporting zero live tasks.
    untracked_launch: bool,
}

#[derive(Default)]
pub struct BackgroundTaskCorrelation {
    harness: BackgroundTaskHarness,
    agy: crate::agy::BackgroundTaskCorrelation,
    claude: ClaudeBackgroundTasks,
    codex: crate::codex::background_tasks::BackgroundTasks,
}

impl std::fmt::Debug for BackgroundTaskCorrelation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.running_launches()).finish()
    }
}

impl BackgroundTaskCorrelation {
    pub fn new(harness: BackgroundTaskHarness) -> Self {
        Self {
            harness,
            ..Self::default()
        }
    }

    pub fn harness(&self) -> BackgroundTaskHarness {
        self.harness
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.harness);
    }

    pub fn has_blocking_task_since(&self, cutoff: i64) -> bool {
        self.running_launches()
            .any(|(_, started, daemon)| !daemon && started > cutoff)
    }

    /// True when a Claude background launch was observed in a shape without a
    /// trackable id. Callers must treat a negative task scan as indeterminate
    /// rather than zero live descendants.
    pub fn has_untracked_launch(&self) -> bool {
        self.claude.untracked_launch
    }

    pub fn agy_running_launches(&self) -> impl Iterator<Item = (String, i64, bool)> + '_ {
        self.agy.running_launches()
    }

    pub fn running_launches(&self) -> impl Iterator<Item = (String, i64, bool)> + '_ {
        self.agy
            .running_launches()
            .chain(
                self.claude
                    .running
                    .iter()
                    .map(|(id, epoch)| (format!("claude:{id}"), *epoch, false)),
            )
            .chain(self.codex.running_launches())
    }

    fn clear_claude_task(&mut self, key: &str) {
        self.claude.running.remove(key);
        if let Some(target) = self.claude.aliases.remove(key) {
            self.claude.running.remove(&target);
        }
        self.claude.aliases.retain(|_, target| target != key);
    }

    pub fn apply_line(&mut self, line: &str, now: i64) {
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match self.harness {
            BackgroundTaskHarness::Antigravity => {
                self.agy.apply_row(&raw, now);
                return;
            }
            BackgroundTaskHarness::Codex => {
                self.codex.apply_row(&raw, now);
                return;
            }
            BackgroundTaskHarness::Claude => {}
        }
        let epoch = raw
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch)
            .unwrap_or(now);
        // toolUseResult is driver metadata beside the message, not a string
        // supplied by the model or arbitrary shell stdout.
        if raw["type"] == "user"
            && let Some(result) = raw.get("toolUseResult").and_then(Value::as_object)
        {
            if let Some(task) = result.get("task") {
                if matches!(task["status"].as_str(), Some("completed" | "failed" | "killed"))
                    && let Some(id) = task["task_id"].as_str()
                {
                    self.clear_claude_task(id);
                }
            } else if result.get("task_type").and_then(Value::as_str).is_some()
                && let Some(id) = result.get("task_id").and_then(Value::as_str)
            {
                // A successful TaskStop result carries `{message, task_id, task_type}`
                // at the top level of toolUseResult with no `task` object and no
                // follow-up notification.
                self.clear_claude_task(id);
            } else {
                let status = result.get("status").and_then(Value::as_str);
                let is_terminal = matches!(status, Some("completed" | "failed" | "killed"));
                let bg_id = non_empty_str(result.get("backgroundTaskId"));
                let task_id = non_empty_str(result.get("taskId")).filter(|_| !is_terminal);
                let agent_id = non_empty_str(result.get("agentId"));
                let is_async =
                    result.get("isAsync").and_then(Value::as_bool) == Some(true) || status == Some("async_launched");
                let tool_use_id = first_tool_result_id(&raw);

                if let Some(id) = bg_id {
                    self.claude.running.entry(id.to_owned()).or_insert(epoch);
                }
                if let Some(id) = task_id {
                    self.claude.running.entry(id.to_owned()).or_insert(epoch);
                }
                if is_async {
                    if let Some(id) = agent_id {
                        self.claude.running.entry(id.to_owned()).or_insert(epoch);
                        if let Some(tuid) = tool_use_id
                            && tuid != id
                        {
                            self.claude.aliases.insert(tuid.to_owned(), id.to_owned());
                        }
                    } else if bg_id.is_none() && task_id.is_none() {
                        if let Some(tuid) = tool_use_id {
                            self.claude.running.entry(tuid.to_owned()).or_insert(epoch);
                        } else {
                            self.claude.untracked_launch = true;
                        }
                    }
                }
                if result
                    .get("backgroundTaskId")
                    .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.trim().is_empty()))
                    || result
                        .get("taskId")
                        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.trim().is_empty()))
                        && !is_terminal
                {
                    self.claude.untracked_launch = true;
                }
            }
        }
        // Queue records are written when the task exits, before its wake-up is
        // delivered. Reading only a subsequent assistant turn would strand a
        // completed command whose notification was never consumed.
        let notification = if raw["type"] == "queue-operation" && raw["operation"] == "enqueue" {
            raw["content"].as_str()
        } else if raw["type"] == "user"
            && (raw["isMeta"] == true
                || raw.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification"))
        {
            raw.pointer("/message/content").and_then(Value::as_str)
        } else {
            None
        };
        if let Some(text) = notification
            && let Some(body) = text.trim_start().strip_prefix("<task-notification>")
            && matches!(tag(body, "status"), Some("completed" | "failed" | "killed"))
        {
            if let Some(id) = tag(body, "task-id") {
                self.clear_claude_task(id);
            }
            if let Some(tuid) = tag(body, "tool-use-id") {
                self.clear_claude_task(tuid);
            }
        }
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn first_tool_result_id(raw: &Value) -> Option<&str> {
    raw.pointer("/message/content")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find_map(|item| {
                (item.get("type").and_then(Value::as_str) == Some("tool_result"))
                    .then(|| non_empty_str(item.get("tool_use_id")))
                    .flatten()
            })
        })
}

fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.split_once(&format!("<{name}>"))?
        .1
        .split_once(&format!("</{name}>"))
        .map(|(value, _)| value.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_metadata_is_only_accepted_from_its_own_harness() {
        let claude_launch = json!({"type":"user", "toolUseResult":{"backgroundTaskId":"check"}}).to_string();
        let agy_launch = json!({"type":"GENERIC", "source":"MODEL", "status":"RUNNING",
            "content":"Tool is running as a background task with task id: conv/check\n"})
        .to_string();
        let mut claude = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        claude.apply_line(&agy_launch, 100);
        assert!(!claude.has_blocking_task_since(0));
        claude.apply_line(&claude_launch, 100);
        assert!(claude.has_blocking_task_since(0));
        claude.reset();
        claude.apply_line(&agy_launch, 100);
        assert!(!claude.has_blocking_task_since(0), "reset preserves the harness");

        let mut agy = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Antigravity);
        agy.apply_line(&claude_launch, 100);
        assert!(!agy.has_blocking_task_since(0));
        agy.apply_line(&agy_launch, 100);
        assert!(agy.has_blocking_task_since(0));

        let mut codex = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Codex);
        codex.apply_line(&claude_launch, 100);
        codex.apply_line(&agy_launch, 100);
        assert!(!codex.has_blocking_task_since(0));
    }

    #[test]
    fn claude_launch_stop_then_queued_completion_without_a_wakeup() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({"type":"user", "toolUseResult":{"backgroundTaskId":"check"}}).to_string(),
            100,
        );
        tasks.apply_line(
            &json!({"type":"assistant", "message":{"content":"I will check again later"}}).to_string(),
            101,
        );
        assert!(tasks.has_blocking_task_since(0));
        tasks.apply_line(&json!({"type":"queue-operation","operation":"enqueue","content":"<task-notification>\n<task-id>check</task-id>\n<status>completed</status>\n</task-notification>"}).to_string(), 1000);
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn prose_and_unrelated_completions_do_not_invent_or_clear_work() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({"type":"assistant","content":"Running in background with ID check"}).to_string(),
            1,
        );
        assert!(!tasks.has_blocking_task_since(0));
        tasks.apply_line(
            &json!({"type":"user","toolUseResult":{"backgroundTaskId":"check"}}).to_string(),
            100,
        );
        tasks.apply_line(
            &json!({"type":"user","toolUseResult":{"task":{"task_id":"other","status":"completed"}}}).to_string(),
            200,
        );
        assert!(tasks.has_blocking_task_since(99));
        assert!(!tasks.has_blocking_task_since(100));
        tasks.apply_line(
            &json!({"type":"user","toolUseResult":{"task":{"task_id":"check","status":"failed"}}}).to_string(),
            201,
        );
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn claude_task_stop_result_clears_without_task_object_or_notification() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({"type":"user", "toolUseResult":{"backgroundTaskId":"bg-1"}}).to_string(),
            100,
        );
        assert!(tasks.has_blocking_task_since(0));
        // Unrelated stop result leaves the launched task running.
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "message": "Successfully stopped task: other",
                    "task_id": "other",
                    "task_type": "local_bash"
                }
            })
            .to_string(),
            150,
        );
        assert!(tasks.has_blocking_task_since(0));
        // Matching TaskStop clears it with no `task` object and no notification.
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "message": "Successfully stopped task: bg-1",
                    "task_id": "bg-1",
                    "task_type": "local_bash"
                }
            })
            .to_string(),
            200,
        );
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn claude_monitor_task_id_launch_and_completion() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "taskId": "mon-42",
                    "timeoutMs": 30000,
                    "persistent": false
                }
            })
            .to_string(),
            100,
        );
        assert!(tasks.has_blocking_task_since(0));
        assert!(!tasks.has_untracked_launch());
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "task": {
                        "task_id": "mon-42",
                        "status": "completed"
                    }
                }
            })
            .to_string(),
            200,
        );
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn claude_monitor_task_stop_and_notification_clear() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "taskId": "mon-1"
                }
            })
            .to_string(),
            100,
        );
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "taskId": "mon-2"
                }
            })
            .to_string(),
            101,
        );
        assert!(tasks.has_blocking_task_since(0));
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "message": "Successfully stopped task: mon-1",
                    "task_id": "mon-1",
                    "task_type": "monitor"
                }
            })
            .to_string(),
            150,
        );
        assert!(tasks.has_blocking_task_since(0));
        tasks.apply_line(
            &json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "content": "<task-notification>\n<task-id>mon-2</task-id>\n<status>completed</status>\n</task-notification>"
            })
            .to_string(),
            200,
        );
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn claude_async_agent_launch_tracks_agent_id_and_tool_use_id() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({
                "type": "user",
                "message": {
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_agent_1",
                            "content": "Async agent launched successfully."
                        }
                    ]
                },
                "toolUseResult": {
                    "isAsync": true,
                    "status": "async_launched",
                    "agentId": "a564c8bb15a6e8912"
                }
            })
            .to_string(),
            100,
        );
        assert!(tasks.has_blocking_task_since(0));
        assert!(!tasks.has_untracked_launch());
        // Clearing via <tool-use-id> matches the alias for agentId.
        tasks.apply_line(
            &json!({
                "type": "user",
                "isMeta": true,
                "origin": { "kind": "task-notification" },
                "message": {
                    "content": "<task-notification>\n<tool-use-id>toolu_agent_1</tool-use-id>\n<status>completed</status>\n</task-notification>"
                }
            })
            .to_string(),
            200,
        );
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn claude_async_agent_launch_without_agent_id_uses_tool_use_id_and_task_stop() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({
                "type": "user",
                "message": {
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_agent_2",
                            "content": "Async agent launched successfully."
                        }
                    ]
                },
                "toolUseResult": {
                    "isAsync": true,
                    "status": "async_launched"
                }
            })
            .to_string(),
            100,
        );
        assert!(tasks.has_blocking_task_since(0));
        assert!(!tasks.has_untracked_launch());
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "message": "Successfully stopped task: toolu_agent_2",
                    "task_id": "toolu_agent_2",
                    "task_type": "local_agent"
                }
            })
            .to_string(),
            200,
        );
        assert!(!tasks.has_blocking_task_since(0));
    }

    #[test]
    fn claude_untrackable_async_launch_marks_untracked() {
        let mut tasks = BackgroundTaskCorrelation::new(BackgroundTaskHarness::Claude);
        tasks.apply_line(
            &json!({
                "type": "user",
                "toolUseResult": {
                    "isAsync": true,
                    "status": "async_launched"
                }
            })
            .to_string(),
            100,
        );
        assert!(!tasks.has_blocking_task_since(0));
        assert!(tasks.has_untracked_launch());
        tasks.reset();
        assert!(!tasks.has_untracked_launch());
    }
}
