//! Stateful ACP journal decoding, shared with transcript projection.

use std::{
    collections::BTreeMap,
    io::{BufRead, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use boss_acp_client::journal::{Direction, WireRecord};
use boss_protocol::{NormalizeError, SessionStartSource, StopReason, WorkerEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ProgressSessionConfig, ProgressSessionNormalizer};

const MODEL_CONFIG_ID: &str = "model";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct JournalState {
    pub root: Option<String>,
    requests: BTreeMap<String, Value>,
    calls: BTreeMap<String, Value>,
    /// Last model confirmed from `session/new`, `session/set_config_option`,
    /// or a root-session `usage.jsonl` record. Restored with the journal so
    /// adoption can re-confirm without promoting the launch fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_model: Option<String>,
    /// Byte offset into the sibling `usage.jsonl` already consumed while
    /// draining the sidecar from the journal directory. Discovery attaches
    /// only to `acp-journal.jsonl`; this is how later plugin model ids land.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    usage_bytes: u64,
}

fn u64_is_zero(value: &u64) -> bool {
    *value == 0
}

fn extract_model_from_json_config_options(options: Option<&Value>) -> Option<String> {
    let options = options?.as_array()?;
    for option in options {
        if option.get("id").and_then(Value::as_str) == Some(MODEL_CONFIG_ID)
            && let Some(value) = option.get("currentValue").and_then(Value::as_str)
        {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_model_from_set_config_request(request: &Value) -> Option<String> {
    let params = request.get("params")?;
    if params.get("configId").and_then(Value::as_str) != Some(MODEL_CONFIG_ID) {
        return None;
    }
    let trimmed = params
        .get("value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    Some(trimmed.to_owned())
}

fn confirm_observed_model(state: &mut JournalState, model: String) -> Option<WorkerEvent> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    if state.observed_model.as_deref() == Some(trimmed) {
        return None;
    }
    state.observed_model = Some(trimmed.to_owned());
    Some(WorkerEvent::SessionStart {
        session_id: state.root.clone()?,
        source: SessionStartSource::Resume,
        model: Some(trimmed.to_owned()),
    })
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
    pub fn decode(&mut self, raw: &Value) -> Result<Vec<WorkerEvent>, NormalizeError> {
        let frame = frame(raw)?;
        let dir = record(raw)?.dir;
        let method = frame["method"].as_str().unwrap_or_default();
        let id = frame["id"].to_string();
        if dir == Direction::ToAgent {
            if matches!(method, "session/new" | "session/prompt" | "session/set_config_option") {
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
                let model = extract_model_from_json_config_options(frame["result"].get("configOptions"))
                    .or_else(|| self.observed_model.clone());
                if let Some(model) = model.as_ref() {
                    self.observed_model = Some(model.clone());
                }
                return Ok(vec![WorkerEvent::SessionStart {
                    session_id: root.to_owned(),
                    source: SessionStartSource::Startup,
                    model,
                }]);
            }
            if request["method"] == "session/set_config_option" {
                let model = extract_model_from_json_config_options(frame["result"].get("configOptions"))
                    .or_else(|| extract_model_from_set_config_request(&request));
                if let Some(model) = model
                    && let Some(event) = confirm_observed_model(self, model)
                {
                    return Ok(vec![event]);
                }
                return Ok(vec![]);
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
    last_text_progress: BTreeMap<String, Instant>,
    /// Not persisted. After restore, emit the stored observed model once so
    /// adoption can confirm it without promoting a launch fallback.
    emitted_live_model: bool,
}

impl OpencodeProgress {
    pub fn new(config: &ProgressSessionConfig) -> Self {
        Self {
            state: JournalState::default(),
            config: config.clone(),
            subagent: false,
            last_text_progress: BTreeMap::new(),
            emitted_live_model: false,
        }
    }

    fn take_restored_model_event(&mut self) -> Option<WorkerEvent> {
        if self.emitted_live_model {
            return None;
        }
        self.emitted_live_model = true;
        let model = self.state.observed_model.as_ref()?;
        let root = self.state.root.as_ref()?;
        Some(WorkerEvent::SessionStart {
            session_id: root.clone(),
            source: SessionStartSource::Resume,
            model: Some(model.clone()),
        })
    }

    fn prepend_restored_model(&mut self, mut events: Vec<WorkerEvent>) -> Vec<WorkerEvent> {
        if let Some(restored) = self.take_restored_model_event() {
            let already = events
                .iter()
                .any(|event| matches!(event, WorkerEvent::SessionStart { model: Some(_), .. }));
            if !already {
                events.insert(0, restored);
            }
        }
        events
    }

    /// Sidecar lines (`usage.jsonl`, throttle telemetry) are not ACP journal
    /// records. Confirm the observed model from root-session, non-subagent,
    /// non-compaction usage; ignore everything else.
    fn decode_usage_sidecar(&mut self, raw: &Value) -> Option<Vec<WorkerEvent>> {
        if raw.get("dir").is_some() || raw.get("line").is_some() {
            return None;
        }
        let Some(session_id) = raw.get("session_id").and_then(Value::as_str) else {
            return Some(Vec::new());
        };
        let is_subagent = raw.get("is_subagent").and_then(Value::as_bool).unwrap_or(false);
        let is_compaction = raw.get("is_compaction").and_then(Value::as_bool).unwrap_or(false);
        if is_subagent || is_compaction {
            return Some(Vec::new());
        }
        let Some(root) = self.state.root.as_deref() else {
            return Some(Vec::new());
        };
        if session_id != root {
            return Some(Vec::new());
        }
        let Some(model) = raw
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Some(Vec::new());
        };
        Some(
            confirm_observed_model(&mut self.state, model.to_owned())
                .into_iter()
                .collect(),
        )
    }

    /// Discovery attaches only to `acp-journal.jsonl`. Plugin `usage.jsonl`
    /// sits beside it; drain unread complete lines whenever the journal
    /// moves so a mid-run model id still reaches live state.
    fn drain_usage_sidecar(&mut self) -> Vec<WorkerEvent> {
        // Usage records name a `session_id`; until `session/new` stamps the
        // root, every line would be skipped while still advancing the offset.
        if self.state.root.is_none() {
            return Vec::new();
        }
        let Some(journal) = self.config.transcript_path.as_ref() else {
            return Vec::new();
        };
        if journal.file_name().is_some_and(|name| name == "usage.jsonl") {
            return Vec::new();
        }
        let path = journal.with_file_name("usage.jsonl");
        let Ok(file) = std::fs::File::open(&path) else {
            return Vec::new();
        };
        let Ok(len) = file.metadata().map(|meta| meta.len()) else {
            return Vec::new();
        };
        if len < self.state.usage_bytes {
            self.state.usage_bytes = 0;
        }
        let mut file = file;
        if file.seek(SeekFrom::Start(self.state.usage_bytes)).is_err() {
            return Vec::new();
        }
        let mut events = Vec::new();
        let mut reader = std::io::BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) if !line.ends_with('\n') => break,
                Ok(_) => {
                    self.state.usage_bytes += line.len() as u64;
                    let Ok(raw) = serde_json::from_str::<Value>(line.trim_end()) else {
                        continue;
                    };
                    if let Some(batch) = self.decode_usage_sidecar(&raw) {
                        events.extend(batch);
                    }
                }
                Err(_) => break,
            }
        }
        events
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
        self.normalize_at(raw, Instant::now(), super::text_progress_batching_enabled())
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
        let path = std::fs::canonicalize(path)?;
        let journal = std::fs::canonicalize(&self.journal).ok();
        if journal.as_ref() == Some(&path) {
            return root_from_journal(&path);
        }
        Ok(None)
    }
}

fn root_from_journal(journal: &Path) -> anyhow::Result<Option<String>> {
    let mut state = JournalState::default();
    for line in std::io::BufReader::new(std::fs::File::open(journal)?).lines() {
        let raw: Value = match serde_json::from_str(&line?) {
            Ok(v) => v,
            Err(_) => break,
        };
        let _ = state.decode(&raw)?;
        if state.root.is_some() {
            return Ok(state.root);
        }
    }
    Ok(None)
}

impl OpencodeProgress {
    pub(super) fn normalize_at(
        &mut self,
        raw: &Value,
        now: Instant,
        batching: bool,
    ) -> Result<Vec<WorkerEvent>, NormalizeError> {
        if let Some(events) = self.decode_usage_sidecar(raw) {
            return Ok(self.prepend_restored_model(events));
        }
        self.subagent = frame(raw)
            .ok()
            .and_then(|f| f["params"]["sessionId"].as_str().map(str::to_owned))
            .is_some_and(|id| self.state.root.as_ref().is_some_and(|root| root != &id));
        let before = serde_json::to_value(&self.state).expect("journal state serialization");
        let events = self.state.decode(raw)?;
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
        // The journal retains every text chunk for transcript projection. Only
        // payload-free liveness notifications are coalesced here; tools and
        // terminal events are never buffered or reordered.
        if batching
            && events
                .iter()
                .any(|event| matches!(event, WorkerEvent::ModelProgress { .. }))
        {
            let session = frame(raw)?["params"]["sessionId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if self
                .last_text_progress
                .get(&session)
                .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(1))
            {
                let drained = self.drain_usage_sidecar();
                return Ok(self.prepend_restored_model(drained));
            }
            self.last_text_progress.insert(session, now);
        }
        let mut events = events;
        events.extend(self.drain_usage_sidecar());
        Ok(self.prepend_restored_model(events))
    }
}
