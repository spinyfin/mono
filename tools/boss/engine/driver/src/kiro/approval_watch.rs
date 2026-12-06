//! Deadlines for native tool approvals, correlated by parent turn and call.
//!
//! A `pending_interaction` of type `tool_approval` is a permission-relay
//! failure in progress. It is never reported as a worker awaiting input.
//! The native record is the trigger; pane text such as "requires approval"
//! only corroborates. An adapter report through `boss-event` (with
//! [`RELAY_FAILURE_FILENAME`] as a durable fallback) fails immediately
//! instead of waiting for [`KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS`].

use super::home;
use super::profile::{KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS, QUALIFIED_KIRO_TOOL_SPECS};
use anyhow::{Context, ensure};
use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Control-dir sidecar written as a durable fallback when the PermissionRequest
/// adapter reports that it could not answer an approval.
pub(super) const RELAY_FAILURE_FILENAME: &str = "permission-relay-failure.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRelayCause {
    #[default]
    UnansweredDeadline,
    AdapterReported,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PermissionRelayFailure {
    pub turn: String,
    pub call: String,
    pub tool: String,
    pub capability: String,
    #[serde(default)]
    #[builder(default)]
    pub cause: PermissionRelayCause,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

impl PermissionRelayFailure {
    fn deadline(turn: String, call: String, tool: String, capability: String) -> Self {
        Self {
            turn,
            call,
            tool,
            capability,
            cause: PermissionRelayCause::UnansweredDeadline,
            detail: None,
            run_id: None,
        }
    }

    pub(super) fn adapter_reported(
        turn: String,
        call: String,
        tool: String,
        capability: String,
        detail: String,
    ) -> Self {
        Self {
            turn,
            call,
            tool,
            capability,
            cause: PermissionRelayCause::AdapterReported,
            detail: Some(detail),
            run_id: None,
        }
    }
}

impl std::fmt::Display for PermissionRelayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.cause {
            PermissionRelayCause::UnansweredDeadline => write!(
                f,
                "Kiro permission relay failed: approval for {} ({}), turn {}, call {} was never answered within {} seconds",
                self.tool, self.capability, self.turn, self.call, KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS
            ),
            PermissionRelayCause::AdapterReported => write!(
                f,
                "Kiro permission relay failed: approval for {} ({}), turn {}, call {} was never answered; the permission adapter reported its own failure{}",
                self.tool,
                self.capability,
                self.turn,
                self.call,
                self.detail
                    .as_deref()
                    .filter(|detail| !detail.is_empty())
                    .map(|detail| format!(": {detail}"))
                    .unwrap_or_default()
            ),
        }
    }
}

impl std::error::Error for PermissionRelayFailure {}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingApproval {
    failure: PermissionRelayFailure,
    deadline_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct ApprovalWatch {
    calls: BTreeMap<(String, String), String>,
    pending: BTreeMap<(String, String), PendingApproval>,
    failed: Option<PermissionRelayFailure>,
}

impl ApprovalWatch {
    pub fn observe(&mut self, raw: &Value, active: Option<&str>) -> anyhow::Result<()> {
        let p = &raw["payload"];
        let kind = p["type"].as_str().unwrap_or_default();
        let turn = p["turnId"]
            .as_str()
            .or_else(|| p["executionId"].as_str())
            .unwrap_or_default();
        let call = p["toolCallId"].as_str().unwrap_or_default();
        let key = (turn.to_owned(), call.to_owned());
        match kind {
            "tool_call" if active == Some(turn) => {
                self.calls
                    .insert(key, p["toolName"].as_str().unwrap_or("unknown tool").into());
            }
            "pending_interaction" if p["interactionType"] == "tool_approval" && active == Some(turn) => {
                ensure!(!call.is_empty(), "Kiro approval has no tool call identity");
                let tool = self
                    .calls
                    .get(&key)
                    .cloned()
                    .or_else(|| p["toolName"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown tool".to_owned());
                let capability = capability_for(&tool);
                let failure = PermissionRelayFailure::deadline(turn.into(), call.into(), tool, capability);
                let deadline_ms = timestamp_ms(raw)? + KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS as i64 * 1000;
                self.pending
                    .entry(key)
                    .or_insert(PendingApproval { failure, deadline_ms });
            }
            "interaction_resolved" => {
                if let Some(pending) = self.pending.remove(&key)
                    && timestamp_ms(raw)? >= pending.deadline_ms
                {
                    self.failed.get_or_insert(pending.failure);
                }
                self.calls.remove(&key);
            }
            "tool_result" => {
                self.calls.remove(&key);
            }
            "turn_end" => self.calls.retain(|(id, _), _| id != turn),
            _ => {}
        }
        Ok(())
    }

    /// Ingest a PermissionRequest adapter report forwarded through `boss-event`.
    /// A failure report fails the watch immediately without waiting for the
    /// native deadline.
    pub fn observe_hook(&mut self, payload: &Value) -> Option<PermissionRelayFailure> {
        if !adapter_reported_failure(payload) {
            return None;
        }
        let failure = failure_from_hook(payload);
        Some(self.failed.get_or_insert(failure).clone())
    }

    pub(super) fn failed(&self) -> Option<&PermissionRelayFailure> {
        self.failed.as_ref()
    }

    pub(super) fn record_failure(&mut self, failure: PermissionRelayFailure) {
        self.failed.get_or_insert(failure);
    }

    pub fn check(&self, now_ms: i64) -> anyhow::Result<()> {
        if let Some(failure) = self.failed.as_ref().or_else(|| {
            self.pending
                .values()
                .find(|pending| now_ms >= pending.deadline_ms)
                .map(|pending| &pending.failure)
        }) {
            return Err(failure.clone().into());
        }
        Ok(())
    }
}

pub(super) fn failure_from_hook(payload: &Value) -> PermissionRelayFailure {
    let tool = payload["tool_name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .unwrap_or("unknown tool")
        .to_owned();
    let capability = payload["permission"]["capability"]
        .as_str()
        .filter(|cap| !cap.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| capability_for(&tool));
    let turn = payload["turnId"]
        .as_str()
        .or_else(|| payload["turn_id"].as_str())
        .or_else(|| payload["executionId"].as_str())
        .or_else(|| payload["session_id"].as_str())
        .unwrap_or("unknown turn")
        .to_owned();
    let call = payload["toolCallId"]
        .as_str()
        .or_else(|| payload["tool_call_id"].as_str())
        .unwrap_or("unknown call")
        .to_owned();
    let detail = payload["detail"]
        .as_str()
        .or_else(|| payload["reason"].as_str())
        .unwrap_or("permission adapter reported failure")
        .to_owned();
    let mut failure = PermissionRelayFailure::adapter_reported(turn, call, tool, capability, detail);
    failure.run_id = payload["run_id"]
        .as_str()
        .or_else(|| payload["_boss_run_id"].as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    failure
}

pub(super) fn load_recorded_failure(
    control: &Path,
    expected_run_id: &str,
) -> anyhow::Result<Option<PermissionRelayFailure>> {
    home::check_private_entry(control)?;
    let path = control.join(RELAY_FAILURE_FILENAME);
    home::check_private_entry(&path)?;
    if !path.exists() {
        return Ok(None);
    }
    let parsed = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PermissionRelayFailure>(&bytes).ok());
    let Some(failure) = parsed else {
        return Ok(Some(PermissionRelayFailure::adapter_reported(
            "unknown turn".into(),
            "unknown call".into(),
            "unknown tool".into(),
            "unknown capability".into(),
            format!("unreadable {RELAY_FAILURE_FILENAME}"),
        )));
    };
    if failure.run_id.as_deref().is_some_and(|id| id != expected_run_id) {
        return Ok(None);
    }
    Ok(Some(failure))
}

pub(super) fn record_adapter_failure(control: &Path, failure: &PermissionRelayFailure) -> anyhow::Result<()> {
    home::check_private_entry(control)?;
    write_blob_atomic_with_mode(
        &control.join(RELAY_FAILURE_FILENAME),
        &serde_json::to_vec(failure)?,
        0o600,
    )?;
    Ok(())
}

/// Pane copy that can corroborate an open approval. It is never the trigger.
#[cfg(test)]
pub(super) fn pane_text_corroborates_approval_prompt(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("requires approval") && lower.contains("allow once")
}

pub(super) fn adapter_reported_failure(payload: &Value) -> bool {
    payload["hook_event_name"] == "PermissionRelayFailure" || payload["permission_relay_failed"] == true
}

fn capability_for(tool: &str) -> String {
    QUALIFIED_KIRO_TOOL_SPECS
        .iter()
        .find(|(name, _, _)| *name == tool)
        .map(|(_, cap, _)| (*cap).to_owned())
        .unwrap_or_else(|| "unknown capability".to_owned())
}

fn timestamp_ms(raw: &Value) -> anyhow::Result<i64> {
    let timestamp = raw["timestamp"]
        .as_str()
        .or_else(|| raw["payload"]["timestamp"].as_str())
        .context("Kiro approval record has no timestamp")?;
    Ok(chrono::DateTime::parse_from_rfc3339(timestamp)?.timestamp_millis())
}
