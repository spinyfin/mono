//! Adapts an opencode worker's wire records to what the coordinator chat
//! reducer reads. The reducer stays the only interpreter of ACP; this adds the
//! facts the engine knows that the wire does not carry in that shape.

use std::collections::{HashMap, VecDeque};

use boss_engine_coordinator_chat::{Direction, IntentRecord, WireRecord};
use serde_json::{Value, json};

/// How the Bedrock plugin starts the error of a tool call a guard refused.
const DENIED_PREFIX: &str = "Boss PreToolUse guard denied";
/// opencode's subagent tool. Its child session is not forwarded over ACP.
const SUBAGENT_TOOL: &str = "task";
/// Tool calls remembered, far more than are ever open at once.
const REMEMBERED: usize = 1_024;

pub(crate) enum Step {
    Intent(IntentRecord),
    Wire(WireRecord),
}

#[derive(Default)]
pub(crate) struct Translator {
    root_session: Option<String>,
    /// Prompts seen so far.
    intent_id: u64,
    /// Tool name by tool call id: the first title, before opencode replaces it
    /// with a description of the call.
    tools: Recent,
    subagents: Subagents,
    open_prompts: Vec<Value>,
}

/// Subagent tool calls by id.
#[derive(Default)]
struct Subagents {
    /// Announced and not yet finished.
    running: Vec<String>,
    finished: Recent,
}

/// The newest [`REMEMBERED`] tool call ids, each with a name.
#[derive(Default)]
struct Recent {
    order: VecDeque<String>,
    names: HashMap<String, String>,
}

impl Recent {
    fn contains(&self, id: &str) -> bool {
        self.names.contains_key(id)
    }

    /// The name held for `id`, taking `name` while there is none.
    fn remember(&mut self, id: &str, name: &str) -> String {
        if !self.contains(id) {
            if self.order.len() >= REMEMBERED
                && let Some(oldest) = self.order.pop_front()
            {
                self.names.remove(&oldest);
            }
            self.order.push_back(id.to_owned());
        }
        let held = self.names.entry(id.to_owned()).or_default();
        if held.is_empty() {
            held.push_str(name);
        }
        held.clone()
    }
}

impl Translator {
    pub(crate) fn translate(&mut self, record: WireRecord) -> Vec<Step> {
        let parsed = match record.invalid {
            None => serde_json::from_str::<Value>(&record.line).ok(),
            Some(_) => None,
        };
        let Some(message) = parsed else {
            return vec![Step::Wire(record)];
        };
        match record.dir {
            Direction::ToAgent => self.outbound(record, &message),
            Direction::FromAgent => self.inbound(record, message),
        }
    }

    /// A record that puts `text` in the root session's conversation.
    pub(crate) fn notice(&self, seq: u64, ts_ms: u64, text: &str) -> WireRecord {
        // `title` is what ACP requires; `message` is what the reducer shows.
        let update = json!({"sessionUpdate": "notice", "severity": "info", "title": text, "message": text});
        WireRecord {
            seq,
            ts_ms,
            dir: Direction::FromAgent,
            line: self.root_update(update),
            invalid: None,
        }
    }

    /// The reducer creates a message for a prompt only when an intent record
    /// claims it. Every worker prompt is one the engine sent.
    fn outbound(&mut self, record: WireRecord, message: &Value) -> Vec<Step> {
        if message["method"] != "session/prompt" {
            return vec![Step::Wire(record)];
        }
        let request_id = &message["id"];
        self.open_prompts.push(request_id.clone());
        self.intent_id += 1;
        let text = message["params"]["prompt"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut steps = Vec::new();
        // Two intent records per prompt, numbered from 1.
        let queued_seq = self.intent_id * 2 - 1;
        for (seq, mut intent) in [
            (
                queued_seq,
                json!({"type": "queued", "intent_id": self.intent_id, "origin": "engine", "text": text}),
            ),
            (
                queued_seq + 1,
                json!({"type": "sent", "intent_id": self.intent_id, "request_id": request_id}),
            ),
        ] {
            intent["seq"] = json!(seq);
            intent["ts_ms"] = json!(record.ts_ms);
            if let Ok(intent) = serde_json::from_value(intent) {
                steps.push(Step::Intent(intent));
            }
        }
        steps.push(Step::Wire(record));
        steps
    }

    fn inbound(&mut self, mut record: WireRecord, mut message: Value) -> Vec<Step> {
        if let Some(session) = message["result"]["sessionId"].as_str() {
            self.root_session.get_or_insert_with(|| session.to_owned());
        }
        if message["method"] == "session/update" {
            let update = &mut message["params"]["update"];
            if !matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update")) {
                return vec![Step::Wire(record)];
            }
            let lifecycle = self.tool_update(update);
            record.line = message.to_string();
            let mut steps = vec![Step::Wire(record.clone())];
            steps.extend(lifecycle.into_iter().map(|update| self.session_update(&record, update)));
            return steps;
        }
        // A subagent still open when its turn ends will never report.
        let answers_prompt = message.get("method").is_none()
            && self
                .open_prompts
                .iter()
                .position(|id| *id == message["id"])
                .is_some_and(|index| {
                    self.open_prompts.swap_remove(index);
                    true
                });
        let mut steps = vec![Step::Wire(record.clone())];
        if answers_prompt {
            for id in std::mem::take(&mut self.subagents.running) {
                let update = subagent_state(&id, "stopped");
                steps.push(self.session_update(&record, update));
                self.subagents.finished.remember(&id, SUBAGENT_TOOL);
            }
        }
        steps
    }

    /// Annotates a tool call update and returns the subagent lifecycle updates
    /// it implies.
    fn tool_update(&mut self, update: &mut Value) -> Vec<Value> {
        let Some(id) = update["toolCallId"].as_str().map(str::to_owned) else {
            return Vec::new();
        };
        let title = update["title"].as_str().unwrap_or_default();
        let name = self.tools.remember(&id, title);
        if name.is_empty() {
            return Vec::new();
        }
        update["_meta"]["claudeCode"]["toolName"] = json!(name);
        let denied = update["rawOutput"]["error"]
            .as_str()
            .is_some_and(|error| error.starts_with(DENIED_PREFIX));
        if denied {
            update["_meta"]["claudeCode"]["nonExecutionKind"] = json!("permission-rule");
        }
        if name != SUBAGENT_TOOL || self.subagents.finished.contains(&id) {
            return Vec::new();
        }
        let terminal = match update["status"].as_str() {
            Some("completed") => Some("completed"),
            Some("failed") => Some("failed"),
            _ => None,
        };
        let mut lifecycle = Vec::new();
        let announced = self.subagents.running.contains(&id);
        let description = update["rawInput"]["description"].as_str();
        if !announced && !denied && (description.is_some() || terminal.is_some()) {
            lifecycle.push(json!({
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": subagent_session(&id),
                "name": description.unwrap_or("Subagent"),
            }));
            self.subagents.running.push(id.clone());
        }
        if let Some(state) = terminal
            && self.subagents.running.contains(&id)
        {
            lifecycle.push(subagent_state(&id, state));
            self.subagents.running.retain(|running| *running != id);
            self.subagents.finished.remember(&id, SUBAGENT_TOOL);
        }
        lifecycle
    }

    /// A `session/update` for the root session, placed at `record`.
    fn session_update(&self, record: &WireRecord, update: Value) -> Step {
        Step::Wire(WireRecord {
            line: self.root_update(update),
            ..record.clone()
        })
    }

    fn root_update(&self, update: Value) -> String {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": self.root_session, "update": update},
        })
        .to_string()
    }
}

fn subagent_session(tool_call_id: &str) -> String {
    format!("{SUBAGENT_TOOL}:{tool_call_id}")
}

fn subagent_state(tool_call_id: &str, state: &str) -> Value {
    json!({
        "sessionUpdate": "subagent_state_update",
        "subagentSessionId": subagent_session(tool_call_id),
        "state": state,
    })
}
