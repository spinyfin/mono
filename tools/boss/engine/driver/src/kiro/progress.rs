//! Native messages are the authority; lifecycle hooks carry no turn identity.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, ensure};
use boss_protocol::{NormalizeError, SessionStartSource, StopReason, WorkerEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    home, integrity,
    turn_boundary::{TurnLedger, is_parent_record, record_key, terminal_reason, turn_id},
};
use crate::transcript_store::persistable_transcript_path;
use crate::{ProgressFileBinding, ProgressSessionConfig, ProgressSessionNormalizer, ProgressStreamSource};

#[derive(Debug, Clone)]
pub(super) struct KiroBinding(pub String);

impl KiroBinding {
    pub fn bound(&self) -> anyhow::Result<Option<(integrity::BoundSessionRecord, PathBuf)>> {
        let control = home::control_dir_for_run(&self.0)?;
        let path = control.join(integrity::BOUND_SESSION_FILENAME);
        home::check_private_entry(&path)?;
        if !path.exists() {
            return Ok(None);
        }
        let bound: integrity::BoundSessionRecord = serde_json::from_slice(&fs::read(path)?)?;
        for part in [&bound.session_id, &bound.workspace_key] {
            ensure!(
                !part.is_empty()
                    && Path::new(part).components().count() == 1
                    && matches!(
                        Path::new(part).components().next(),
                        Some(std::path::Component::Normal(_))
                    ),
                "invalid Kiro bound session component"
            );
        }
        let kiro_home = home::kiro_home_for_run(&self.0)?;
        let root = home::verified_sessions_dir(&kiro_home, &self.0)?;
        let messages = root
            .join(&bound.workspace_key)
            .join(&bound.session_id)
            .join("messages.jsonl");
        for path in [
            &root,
            &root.join(&bound.workspace_key),
            messages.parent().expect("parent"),
            &messages,
        ] {
            home::check_private_entry(path)?;
        }
        Ok(Some((bound, messages)))
    }

    pub fn verify_boundary(&self) -> anyhow::Result<()> {
        let manifest = integrity::read_manifest(
            &home::control_dir_for_run(&self.0)?.join(integrity::INTEGRITY_MANIFEST_FILENAME),
        )?;
        ensure!(
            manifest.run_id == self.0,
            "Kiro integrity manifest belongs to another run"
        );
        ensure!(
            integrity::verify_turn_boundary(&manifest)? == crate::SettingsLogCheck::ConsistentSoFar,
            "Kiro boundary arrived before the integrity handshake completed"
        );
        Ok(())
    }
}

impl ProgressFileBinding for KiroBinding {
    fn session_for_file(&self, path: &Path) -> anyhow::Result<Option<String>> {
        let Some((bound, messages)) = self.bound()? else {
            return Ok(None);
        };
        if !messages.exists() || fs::canonicalize(messages)? != path {
            return Ok(None);
        }
        Ok(Some(bound.session_id))
    }
}

#[derive(Default, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
struct ProgressState {
    run_id: String,
    session_id: String,
    ledger: TurnLedger,
    seen: VecDeque<String>,
    pending_prompt: String,
    tools: BTreeMap<String, Value>,
    started: bool,
    baseline: usize,
}

/// The `modelId` Kiro wrote to the `session.json` beside `messages`, if readable.
fn recorded_model(messages: &Path) -> Option<String> {
    let path = messages.with_file_name("session.json");
    home::check_private_entry(&path).ok()?;
    let data: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let model = data["modelId"].as_str()?.trim();
    (!model.is_empty()).then(|| model.to_owned())
}

pub(super) struct KiroProgress {
    config: ProgressSessionConfig,
    state: ProgressState,
    bound: Option<integrity::BoundSessionRecord>,
    /// The bound parent's `messages.jsonl`, refreshed with `bound`.
    messages: Option<PathBuf>,
    manifest: Option<integrity::KiroIntegrityManifest>,
}

impl KiroProgress {
    pub fn new(config: &ProgressSessionConfig) -> Self {
        Self {
            config: config.clone(),
            bound: None,
            messages: None,
            manifest: None,
            state: ProgressState {
                run_id: config.run_id.clone().unwrap_or_default(),
                ..Default::default()
            },
        }
    }

    fn decode(&mut self, raw: &Value) -> anyhow::Result<Vec<WorkerEvent>> {
        // Hooks remain available for authorization and corroboration. Neither a
        // Stop, SessionEnd nor UserPromptSubmit callback advances native state.
        // An adapter-reported PermissionRelayFailure shortens the approval watch
        // immediately on the run-bound boss-event path.
        if self.config.source != ProgressStreamSource::AgentJsonlFile {
            if super::approval_watch::adapter_reported_failure(raw) {
                ensure!(
                    !self.state.run_id.is_empty(),
                    "Kiro PermissionRelayFailure event has no run_id"
                );
                if let Some(failure) = super::native_records::observe_hook(&self.state.run_id, raw)?
                    && let Ok(control) = home::control_dir_for_run(&self.state.run_id)
                {
                    let _ = super::approval_watch::record_adapter_failure(&control, &failure);
                }
            }
            return Ok(vec![]);
        }
        if self.bound.is_none() || raw["payload"]["type"] == "turn_start" {
            let binding = KiroBinding(self.state.run_id.clone());
            let (bound, path) = binding
                .bound()?
                .context("Kiro progress has no authenticated parent binding")?;
            let canonical = fs::canonicalize(&path)?;
            ensure!(
                self.config
                    .transcript_path
                    .as_deref()
                    .is_none_or(|p| fs::canonicalize(p).ok().as_ref() == Some(&canonical)),
                "Kiro progress file is not the parent"
            );
            self.bound = Some(bound);
            self.messages = Some(canonical);
        }
        let bound = self.bound.as_ref().context("Kiro parent binding unavailable")?;
        if !is_parent_record(raw, &bound.session_id) {
            return Ok(vec![]);
        }
        ensure!(
            self.state.session_id.is_empty() || self.state.session_id == bound.session_id,
            "Kiro parent binding changed"
        );
        self.state.session_id = bound.session_id.clone();
        if self.manifest.is_none() || raw["payload"]["type"] == "turn_start" {
            self.manifest = Some(integrity::read_manifest(
                &home::control_dir_for_run(&self.state.run_id)?.join(integrity::INTEGRITY_MANIFEST_FILENAME),
            )?);
        }
        let manifest = self.manifest.as_ref().context("Kiro manifest unavailable")?;
        if self.state.baseline != manifest.baseline_turn_starts {
            self.state.baseline = manifest.baseline_turn_starts;
            self.state.started = false;
        }
        if let Some(store) = &self.config.identity_store {
            let (claimed, _) = store
                .claim_progress_identity_if_absent(&self.state.run_id, &self.state.session_id)
                .map_err(anyhow::Error::msg)?;
            ensure!(
                claimed == self.state.session_id,
                "Kiro native parent differs from the durable run identity"
            );
        }
        let payload = &raw["payload"];
        let kind = payload["type"].as_str().unwrap_or_default();
        let key = record_key(raw);
        if self.state.seen.contains(&key) {
            return Ok(vec![]);
        }
        if matches!(kind, "turn_start" | "turn_end") {
            self.state.ledger.apply_credit_refusals(&self.state.run_id)?;
        }
        let new_boundary = self.state.ledger.observe(payload)?;
        self.state.seen.push_back(key);
        if self.state.seen.len() > 512 {
            self.state.seen.pop_front();
        }
        if kind == "user" {
            self.state.pending_prompt = text(&payload["content"]);
        }
        if self.state.ledger.turns.len() <= manifest.baseline_turn_starts {
            return Ok(vec![]);
        }
        if matches!(kind, "assistant" | "tool_call" | "tool_result")
            && self
                .state
                .ledger
                .active
                .as_deref()
                .is_none_or(|active| turn_id(payload) != Some(active))
        {
            return Ok(vec![]);
        }
        let session_id = self.state.session_id.clone();
        let mut events = Vec::new();
        match kind {
            "user" => self.state.pending_prompt = text(&payload["content"]),
            "turn_start" if new_boundary => {
                if !self.state.started {
                    events.push(WorkerEvent::SessionStart {
                        session_id: session_id.clone(),
                        source: if manifest.resume_session_id.is_some() {
                            SessionStartSource::Resume
                        } else {
                            SessionStartSource::Startup
                        },
                        // What Kiro recorded, never the launch request.
                        model: self.messages.as_deref().and_then(recorded_model),
                    });
                    self.state.started = true;
                }
                events.push(WorkerEvent::UserPromptSubmit {
                    session_id,
                    prompt: std::mem::take(&mut self.state.pending_prompt),
                });
            }
            _ if new_boundary && terminal_reason(payload).is_some() => {
                self.state.tools.clear();
                events.push(WorkerEvent::Stop {
                    session_id,
                    stop_hook_active: false,
                    stop_reason: match terminal_reason(payload) {
                        Some("cancelled") => StopReason::Interrupted,
                        Some("end_turn") => StopReason::Completed,
                        _ => StopReason::Other,
                    },
                });
            }
            "assistant" => events.push(WorkerEvent::ModelProgress { session_id }),
            "tool_call" | "tool_result" => {
                let id = payload["toolCallId"]
                    .as_str()
                    .context("Kiro tool record has no call id")?;
                if kind == "tool_call" {
                    self.state.tools.insert(id.to_owned(), payload.clone());
                    events.push(tool_event(&session_id, payload, None)?);
                } else if let Some(call) = self.state.tools.remove(id) {
                    events.push(tool_event(&session_id, &call, Some(payload))?);
                }
            }
            // Usage and heartbeats are bookkeeping, never semantic progress.
            _ => {}
        }
        Ok(events)
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|v| v["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool_event(session: &str, call: &Value, result: Option<&Value>) -> anyhow::Result<WorkerEvent> {
    let native = call["toolName"].as_str().unwrap_or_default();
    let tool_input = call
        .get("args")
        .or_else(|| call.get("input"))
        .or_else(|| call.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    // Keep native tool names and operands aligned with the existing hook
    // adapter so semantic progress and the authorization audit agree.
    super::normalize_kiro_progress_event(&json!({
        "hook_event_name": if result.is_some() { "PostToolUse" } else { "PreToolUse" },
        "session_id": session,
        "tool_name": native,
        "tool_input": tool_input,
        "tool_response": result,
    }))
    .map_err(anyhow::Error::msg)
}

impl ProgressSessionNormalizer for KiroProgress {
    fn normalize_progress_event(&mut self, raw: &Value) -> Result<WorkerEvent, NormalizeError> {
        self.normalize_progress_events(raw)?
            .pop()
            .ok_or_else(|| NormalizeError::UnknownEvent("kiro corroboration or replay".into()))
    }
    fn normalize_progress_events(&mut self, raw: &Value) -> Result<Vec<WorkerEvent>, NormalizeError> {
        self.decode(raw)
            .map_err(|err| NormalizeError::Malformed(format!("{err:#}")))
    }
    fn transcript_path_for_session(&mut self, _: &Value) -> Option<String> {
        let (_, messages) = KiroBinding(self.state.run_id.clone()).bound().ok().flatten()?;
        Some(persistable_transcript_path(&messages).to_string_lossy().into_owned())
    }
    fn resume_state(&self) -> Option<Value> {
        Some(serde_json::to_value(&self.state).expect("serializable state"))
    }
    fn restore_resume_state(&mut self, value: &Value) -> Result<(), String> {
        let state: ProgressState = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        if state.run_id != self.state.run_id {
            return Err("Kiro checkpoint belongs to another run".into());
        }
        self.state = state;
        Ok(())
    }
}

pub(super) fn binding(run: &str) -> Arc<dyn ProgressFileBinding> {
    Arc::new(KiroBinding(run.to_owned()))
}
