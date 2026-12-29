//! Stateful ACP journal decoding, shared with transcript projection.

use std::{
    collections::BTreeMap,
    io::BufRead,
    path::{Path, PathBuf},
};

use boss_acp_client::journal::{Direction, WireRecord};
use boss_protocol::{NormalizeError, SessionStartSource, StopReason, WorkerEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ProgressSessionConfig, ProgressSessionNormalizer};

/// Live worker display when launch/execution data has no model.
const UNKNOWN_LIVE_MODEL: &str = "unknown";

fn trimmed_model(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

/// Model frozen on the run's launch / execution row.
fn resolve_launched_model(config: &ProgressSessionConfig) -> Option<String> {
    let (Some(store), Some(run_id)) = (&config.identity_store, config.run_id.as_deref()) else {
        return None;
    };
    match store.launched_model(run_id) {
        Ok(model) => trimmed_model(model.as_deref()),
        Err(err) => {
            tracing::warn!(
                run_id,
                error = %err,
                "ACP progress: failed to read launched model from identity store"
            );
            None
        }
    }
}

fn session_start_model(launched_model: Option<&str>) -> String {
    trimmed_model(launched_model).unwrap_or_else(|| UNKNOWN_LIVE_MODEL.to_owned())
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct JournalState {
    pub root: Option<String>,
    requests: BTreeMap<String, Value>,
    calls: BTreeMap<String, Value>,
}

pub(super) fn frame(raw: &Value) -> Result<Value, NormalizeError> {
    let record = record(raw)?;
    serde_json::from_str(&record.line).map_err(|e| NormalizeError::Malformed(e.to_string()))
}

pub(super) fn record(raw: &Value) -> Result<WireRecord, NormalizeError> {
    let record: WireRecord =
        serde_json::from_value(raw.clone()).map_err(|e| NormalizeError::Malformed(e.to_string()))?;
    if let Some(reason) = &record.invalid {
        return Err(NormalizeError::Malformed(reason.clone()));
    }
    Ok(record)
}

pub(super) fn text_blocks(value: &Value) -> String {
    value
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|v| v["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn tool_name(update: &Value) -> &str {
    if update["rawInput"]["command"].is_string() {
        return "Bash";
    }
    if update["rawInput"]["filePath"].is_string() && update["rawInput"]["content"].is_string() {
        return "Write";
    }
    match update["title"].as_str().unwrap_or_default() {
        "bash" => "Bash",
        "read" => "Read",
        "write" => "Write",
        "edit" | "apply_patch" => "Edit",
        "grep" => "Grep",
        "glob" => "Glob",
        "task" => "Agent",
        _ => match update["kind"].as_str().unwrap_or_default() {
            "execute" => "Bash",
            "read" => "Read",
            "edit" => "Edit",
            "search" => "Grep",
            _ => "Agent",
        },
    }
}

impl JournalState {
    pub fn decode(&mut self, raw: &Value, launched_model: Option<&str>) -> Result<Vec<WorkerEvent>, NormalizeError> {
        let frame = frame(raw)?;
        let dir = record(raw)?.dir;
        let method = frame["method"].as_str().unwrap_or_default();
        let id = frame["id"].to_string();
        if dir == Direction::ToAgent {
            if matches!(method, "session/new" | "session/prompt") {
                if self.requests.len() >= 1024 {
                    return Err(NormalizeError::Malformed("too many pending ACP requests".into()));
                }
                self.requests.insert(id, frame.clone());
            }
            if method == "session/prompt"
                && let Some(root) = &self.root
                && frame["params"]["sessionId"].as_str() == Some(root)
            {
                return Ok(vec![WorkerEvent::UserPromptSubmit {
                    session_id: root.clone(),
                    prompt: text_blocks(&frame["params"]["prompt"]),
                }]);
            }
            return Ok(vec![]);
        }
        if method.is_empty()
            && let Some(request) = self.requests.remove(&id)
        {
            if request["method"] == "session/new" {
                let root = frame["result"]["sessionId"]
                    .as_str()
                    .ok_or(NormalizeError::MissingField("sessionId"))?;
                if self.root.as_deref().is_some_and(|old| old != root) {
                    return Err(NormalizeError::Malformed("ACP root session changed".into()));
                }
                self.root = Some(root.to_owned());
                return Ok(vec![WorkerEvent::SessionStart {
                    session_id: root.to_owned(),
                    source: SessionStartSource::Startup,
                    model: Some(session_start_model(launched_model)),
                }]);
            }
            if request["method"] == "session/prompt"
                && let Some(root) = &self.root
                && request["params"]["sessionId"].as_str() == Some(root)
            {
                let mut events = Vec::new();
                if let Some(error) = frame.get("error") {
                    events.push(WorkerEvent::Notification {
                        session_id: root.clone(),
                        message: crate::redact_diagnostic(&error.to_string()),
                    });
                }
                events.push(WorkerEvent::Stop {
                    session_id: root.clone(),
                    stop_hook_active: false,
                    stop_reason: if frame["result"]["stopReason"] == "cancelled" {
                        StopReason::Interrupted
                    } else if frame.get("error").is_some() {
                        StopReason::Other
                    } else {
                        StopReason::Completed
                    },
                });
                return Ok(events);
            }
        }
        if method != "session/update" {
            return Ok(vec![]);
        }
        let root = self
            .root
            .clone()
            .ok_or(NormalizeError::MissingField("root sessionId"))?;
        let update = &frame["params"]["update"];
        let session = frame["params"]["sessionId"]
            .as_str()
            .ok_or(NormalizeError::MissingField("sessionId"))?;
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" | "agent_thought_chunk" => Ok(vec![WorkerEvent::ModelProgress { session_id: root }]),
            "tool_call" | "tool_call_update" => {
                let call_id = update["toolCallId"]
                    .as_str()
                    .ok_or(NormalizeError::MissingField("toolCallId"))?;
                let key = format!("{session}:{call_id}");
                let first = !self.calls.contains_key(&key);
                if first && self.calls.len() >= 4096 {
                    return Err(NormalizeError::Malformed("too many pending ACP tools".into()));
                }
                let call = self.calls.entry(key.clone()).or_insert_with(|| json!({}));
                for field in ["title", "kind", "rawInput"] {
                    if let Some(value) = update.get(field) {
                        call[field] = value.clone();
                    }
                }
                let tool_name = tool_name(call).to_owned();
                let mut input = call["rawInput"].clone();
                if let Some(path) = input["filePath"].as_str().map(str::to_owned) {
                    input["file_path"] = json!(path);
                }
                if matches!(update["status"].as_str(), Some("completed" | "failed")) {
                    let output = &update["rawOutput"];
                    let stdout = output["output"].as_str().map(str::to_owned).unwrap_or_else(|| {
                        update["content"]
                            .as_array()
                            .map(|c| {
                                c.iter()
                                    .filter_map(|v| v["content"]["text"].as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default()
                    });
                    let response = json!({"stdout": stdout, "stderr": "", "exit_code": output["metadata"]["exit"], "is_error": update["status"] == "failed"});
                    self.calls.remove(&key);
                    return Ok(vec![WorkerEvent::PostToolUse {
                        session_id: root,
                        tool_name,
                        tool_input: input,
                        tool_response: response,
                    }]);
                }
                if first || update.get("rawInput").is_some() {
                    Ok(vec![WorkerEvent::PreToolUse {
                        session_id: root,
                        tool_name,
                        tool_input: input,
                    }])
                } else {
                    Ok(vec![])
                }
            }
            _ => Ok(vec![]),
        }
    }
}

pub struct OpencodeProgress {
    state: JournalState,
    config: ProgressSessionConfig,
    subagent: bool,
    launched_model: Option<String>,
}

impl OpencodeProgress {
    pub fn new(config: &ProgressSessionConfig) -> Self {
        Self {
            state: JournalState::default(),
            launched_model: resolve_launched_model(config),
            config: config.clone(),
            subagent: false,
        }
    }
}

impl ProgressSessionNormalizer for OpencodeProgress {
    fn normalize_progress_event(&mut self, raw: &Value) -> Result<WorkerEvent, NormalizeError> {
        self.normalize_progress_events(raw)?
            .into_iter()
            .next()
            .ok_or_else(|| NormalizeError::UnknownEvent("ACP bookkeeping".into()))
    }
    fn normalize_progress_events(&mut self, raw: &Value) -> Result<Vec<WorkerEvent>, NormalizeError> {
        self.subagent = frame(raw)
            .ok()
            .and_then(|f| f["params"]["sessionId"].as_str().map(str::to_owned))
            .is_some_and(|id| self.state.root.as_ref().is_some_and(|root| root != &id));
        let before = serde_json::to_value(&self.state).expect("journal state serialization");
        let events = self.state.decode(raw, self.launched_model.as_deref())?;
        if events.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::SessionStart {
                    model: Some(model),
                    ..
                } if model == UNKNOWN_LIVE_MODEL
            )
        }) {
            tracing::warn!(
                run_id = self.config.run_id.as_deref(),
                "ACP SessionStart: launched model unavailable; reporting unknown"
            );
        }
        if events.iter().any(|e| matches!(e, WorkerEvent::SessionStart { .. }))
            && let (Some(store), Some(run), Some(root)) =
                (&self.config.identity_store, &self.config.run_id, &self.state.root)
        {
            let result = store.claim_progress_identity_if_absent(run, root);
            let error = match result {
                Ok((stored, _)) if stored == *root => None,
                Ok(_) => Some(NormalizeError::Malformed(
                    "ACP session differs from recorded root".into(),
                )),
                Err(e) => Some(NormalizeError::IdentityStoreTransient(e)),
            };
            if let Some(error) = error {
                self.state = serde_json::from_value(before).expect("saved journal state");
                return Err(error);
            }
        }
        Ok(events)
    }
    fn tool_call_id(&self, raw: &Value) -> Option<String> {
        let f = frame(raw).ok()?;
        Some(format!(
            "{}:{}",
            f["params"]["sessionId"].as_str()?,
            f["params"]["update"]["toolCallId"].as_str()?
        ))
    }
    fn last_event_from_subagent(&self) -> bool {
        self.subagent
    }
    fn transcript_path_for_session(&mut self, _: &Value) -> Option<String> {
        self.state.root.as_ref()?;
        self.config.transcript_path.as_ref().map(|p| {
            crate::transcript_store::persistable_transcript_path(p)
                .display()
                .to_string()
        })
    }
    fn resume_state(&self) -> Option<Value> {
        serde_json::to_value(&self.state).ok()
    }
    fn restore_resume_state(&mut self, state: &Value) -> Result<(), String> {
        self.state = serde_json::from_value(state.clone()).map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct JournalBinding {
    pub journal: PathBuf,
}

impl crate::ProgressFileBinding for JournalBinding {
    fn session_for_file(&self, path: &Path) -> anyhow::Result<Option<String>> {
        if std::fs::canonicalize(path)? != std::fs::canonicalize(&self.journal)? {
            return Ok(None);
        }
        let mut state = JournalState::default();
        for line in std::io::BufReader::new(std::fs::File::open(path)?).lines() {
            let raw: Value = match serde_json::from_str(&line?) {
                Ok(v) => v,
                Err(_) => break,
            };
            let _ = state.decode(&raw, None)?;
            if state.root.is_some() {
                return Ok(state.root);
            }
        }
        Ok(None)
    }
}
