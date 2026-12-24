//! Correlate tool calls across hook connections, by (conversation, id) rather than args.
//!
//! Calls from the claimed parent and from native child conversations are all
//! tracked; a `PostToolUse` closes only the call with the same conversation
//! and id, so a child's event can never close the parent's call. Unmatched
//! calls from every conversation are flagged at the claimed parent's idle
//! `Stop`.
//!
//! How agy reports each kind of call (captured in
//! `testdata/tool_outcomes_1.6.1/`): `search_web`, `schedule` and a
//! `run_command` moved to the background all send `PostToolUse` when the work
//! finishes, ahead of the fully idle `Stop`. A `run_command` started as a
//! daemon is still running at that `Stop`, and a denied call never sends
//! `PostToolUse` at all. [`unobserved_call_cannot_change_files`] tells the
//! consumer which unmatched calls leave nothing unknown about the workspace.
//!
//! The snapshot lives in the in-memory progress-session state of the events
//! socket (and is restored from it per hook connection). It is not persisted
//! across engine restarts: a restart between a refused `PreToolUse` and the
//! parent's idle `Stop` loses the pending calls, so a missed refusal in that
//! window is possible and this detector must not be assumed complete.

use std::collections::{BTreeMap, BTreeSet};

use boss_protocol::WorkerEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Identifies Antigravity evidence inside the shared unobserved-command marker.
pub const REFUSED_TOOL_PREFIX: &str = "agy refused/unobserved tool: ";

/// Tag placed between `UNOBSERVED_COMMAND_MARKER` and `REFUSED_TOOL_PREFIX` for
/// a `run_command` that started without `PostToolUseFailure` and still has no
/// `PostToolUse` at an idle `Stop`. Kept off denied calls so they continue to
/// clear after one refusal.
pub const RUNNING_COMMAND_TAG: &str = "[running] ";

/// Internal marker emitted when an active `run_command` previously flagged as
/// running finally receives its matching `PostToolUse`.
pub const COMMAND_RESOLVED_MARKER: &str = "[agy-command-resolved]";

/// agy tools that only read, search, plan or set a timer. None of them can
/// change the workspace, whether it ran, failed or was denied. Anything not
/// listed (shell commands, edits, subagents, MCP calls, unknown tools) is
/// assumed able to.
const FILE_SAFE_TOOLS: &[&str] = &[
    "find_by_name",
    "glob",
    "grep",
    "grep_search",
    "list_dir",
    "read_file",
    "read_url_content",
    "schedule",
    "search_web",
    "update_steps",
    "view_content_chunk",
    "view_file",
];

/// Longest command line quoted in an unobserved-call message.
const MAX_COMMAND_CHARS: usize = 200;

/// Whether an unobserved-call message from this module names a tool that
/// cannot change files. False for anything it cannot parse.
pub fn unobserved_call_cannot_change_files(message: &str) -> bool {
    message
        .strip_prefix(REFUSED_TOOL_PREFIX)
        .and_then(|call| call.split_once(", tool="))
        .is_some_and(|(_, rest)| {
            let name = rest.split_once(", ").map_or(rest, |(name, _)| name);
            FILE_SAFE_TOOLS.contains(&name)
        })
}

/// The shell command a call asked for, as one redacted and bounded line, so a
/// refusal can say which command is unconfirmed.
fn command_line(raw: &Value) -> Option<String> {
    let args = raw.pointer("/toolCall/args")?;
    let command = ["CommandLine", "command", "commandLine"]
        .iter()
        .find_map(|key| args.get(key)?.as_str())?;
    let line = boss_engine_live_status_redact::redact_credentials(command)
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return None;
    }
    Some(match line.char_indices().nth(MAX_COMMAND_CHARS) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    })
}

/// Whether an unobserved-call message from this module names a `run_command`.
fn is_run_command(message: &str) -> bool {
    message
        .strip_prefix(REFUSED_TOOL_PREFIX)
        .and_then(|call| call.split_once(", tool="))
        .is_some_and(|(_, rest)| {
            let name = rest.split_once(", ").map_or(rest, |(name, _)| name);
            name == "run_command"
        })
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct PendingTools {
    /// Keyed by `conversation/toolCall.id`.
    calls: BTreeMap<String, String>,
    /// Keys that received `PostToolUseFailure` (denied by the harness guard).
    /// Denied calls never send `PostToolUse`, so they are drained as one-shot
    /// unobserved calls rather than kept active as running commands.
    #[serde(default)]
    denied: BTreeSet<String>,
    /// Started `run_command` calls already emitted as running at an idle `Stop`
    /// and still awaiting a matching `PostToolUse`.
    #[serde(default)]
    active_commands: BTreeMap<String, String>,
    #[serde(default)]
    missing_id: bool,
}

fn call_key(conversation: &str, id: &str) -> String {
    format!("{conversation}/{id}")
}

impl PendingTools {
    pub(super) fn observe(
        &mut self,
        raw: &Value,
        event: &WorkerEvent,
        is_failure: bool,
        parent: Option<&str>,
    ) -> Vec<WorkerEvent> {
        if parent.is_none() {
            return Vec::new();
        }
        let (session_id, starting) = if is_failure {
            let Some(session_id) = raw.get("conversationId").and_then(Value::as_str) else {
                return Vec::new();
            };
            let Some(id) = raw
                .pointer("/toolCall/id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                return Vec::new();
            };
            let key = call_key(session_id, id);
            // A denial reported after the idle `Stop` must release a command
            // that `drain` already took to be running.
            let resolved = self.resolve_active(&key, session_id);
            self.denied.insert(key);
            return resolved;
        } else {
            match event {
                WorkerEvent::PreToolUse { session_id, .. } => (session_id.as_str(), true),
                WorkerEvent::PostToolUse { session_id, .. } => (session_id.as_str(), false),
                _ => return Vec::new(),
            }
        };
        let Some(id) = raw
            .pointer("/toolCall/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            self.missing_id |= starting;
            return Vec::new();
        };
        if starting {
            let name = raw
                .pointer("/toolCall/name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            self.calls.entry(call_key(session_id, id)).or_insert_with(|| {
                // Retain no prompt or tool arguments beyond a shell command's own line.
                let call = format!("{REFUSED_TOOL_PREFIX}conversation={session_id}, call={id}, tool={name}");
                match command_line(raw).filter(|_| name == "run_command") {
                    Some(command) => format!("{call}, command={command}"),
                    None => call,
                }
            });
            Vec::new()
        } else {
            let key = call_key(session_id, id);
            self.calls.remove(&key);
            self.denied.remove(&key);
            self.resolve_active(&key, session_id)
        }
    }

    fn resolve_active(&mut self, key: &str, session_id: &str) -> Vec<WorkerEvent> {
        self.active_commands
            .remove(key)
            .map(|call| WorkerEvent::Notification {
                session_id: session_id.to_owned(),
                message: format!("{COMMAND_RESOLVED_MARKER} {call}"),
            })
            .into_iter()
            .collect()
    }

    pub(super) fn drain(&mut self, session_id: &str) -> Vec<WorkerEvent> {
        let denied = std::mem::take(&mut self.denied);
        let mut notifications = Vec::new();
        for (key, call) in std::mem::take(&mut self.calls) {
            let message = if !denied.contains(&key) && is_run_command(&call) {
                self.active_commands.insert(key, call.clone());
                crate::codex::unobserved_command_notification(&format!("{RUNNING_COMMAND_TAG}{call}"))
            } else {
                crate::codex::unobserved_command_notification(&call)
            };
            notifications.push(WorkerEvent::Notification {
                session_id: session_id.to_owned(),
                message,
            });
        }
        if std::mem::take(&mut self.missing_id) {
            let call = format!(
                "{REFUSED_TOOL_PREFIX}conversation={session_id}, missing toolCall.id; completion cannot be correlated"
            );
            notifications.push(WorkerEvent::Notification {
                session_id: session_id.to_owned(),
                message: crate::codex::unobserved_command_notification(&call),
            });
        }
        notifications
    }
}
