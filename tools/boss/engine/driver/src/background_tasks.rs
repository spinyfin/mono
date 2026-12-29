//! Native background-task lifecycles. Assistant text is never a task signal.
//!
//! Claude records Bash's `backgroundTaskId` and queues a task notification on
//! exit, independently of whether another model turn starts. Codex records
//! yielded command results and later correlated results. Antigravity has its
//! own RUNNING/completion rows. Other harnesses do not currently expose a
//! background-task lifecycle here; absence of evidence is not a human ask.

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
pub struct BackgroundTaskCorrelation {
    harness: BackgroundTaskHarness,
    agy: crate::agy::BackgroundTaskCorrelation,
    claude: HashMap<String, i64>,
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

    pub fn agy_running_launches(&self) -> impl Iterator<Item = (String, i64, bool)> + '_ {
        self.agy.running_launches()
    }

    pub fn running_launches(&self) -> impl Iterator<Item = (String, i64, bool)> + '_ {
        self.agy
            .running_launches()
            .chain(
                self.claude
                    .iter()
                    .map(|(id, epoch)| (format!("claude:{id}"), *epoch, false)),
            )
            .chain(self.codex.running_launches())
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
        if raw["type"] == "user" {
            if let Some(id) = raw.pointer("/toolUseResult/backgroundTaskId").and_then(Value::as_str) {
                self.claude.entry(id.to_owned()).or_insert(epoch);
            }
            if let Some(task) = raw.pointer("/toolUseResult/task")
                && matches!(task["status"].as_str(), Some("completed" | "failed" | "killed"))
                && let Some(id) = task["task_id"].as_str()
            {
                self.claude.remove(id);
            }
            // A successful TaskStop result carries `{message, task_id, task_type}`
            // at the top level of toolUseResult with no `task` object and no
            // follow-up notification.
            if raw.pointer("/toolUseResult/task").is_none()
                && raw
                    .pointer("/toolUseResult/task_type")
                    .and_then(Value::as_str)
                    .is_some()
                && let Some(id) = raw.pointer("/toolUseResult/task_id").and_then(Value::as_str)
            {
                self.claude.remove(id);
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
            && let Some(id) = tag(body, "task-id")
            && matches!(tag(body, "status"), Some("completed" | "failed" | "killed"))
        {
            self.claude.remove(id);
        }
    }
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
}
