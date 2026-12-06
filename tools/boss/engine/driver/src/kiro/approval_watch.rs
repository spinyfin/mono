//! Deadlines for native tool approvals, correlated by parent turn and call.

use super::profile::{KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS, QUALIFIED_KIRO_TOOL_SPECS};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionRelayFailure {
    pub turn: String,
    pub call: String,
    pub tool: String,
    pub capability: String,
}

impl std::fmt::Display for PermissionRelayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Kiro permission relay failed: approval for {} ({}), turn {}, call {} was never answered within 45 seconds",
            self.tool, self.capability, self.turn, self.call
        )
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
                    .context("Kiro approval has no matching tool call")?
                    .clone();
                let capability = QUALIFIED_KIRO_TOOL_SPECS
                    .iter()
                    .find(|(name, _, _)| *name == tool)
                    .map(|(_, cap, _)| *cap)
                    .unwrap_or("unknown capability")
                    .to_owned();
                let deadline_ms = timestamp_ms(raw)? + KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS as i64 * 1000;
                self.pending.entry(key).or_insert(PendingApproval {
                    failure: PermissionRelayFailure {
                        turn: turn.into(),
                        call: call.into(),
                        tool,
                        capability,
                    },
                    deadline_ms,
                });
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

    pub fn check(&self, now_ms: i64) -> anyhow::Result<()> {
        if let Some(failure) = self.failed.as_ref().or_else(|| {
            self.pending
                .values()
                .find(|p| now_ms >= p.deadline_ms)
                .map(|p| &p.failure)
        }) {
            return Err(failure.clone().into());
        }
        Ok(())
    }
}

fn timestamp_ms(raw: &Value) -> anyhow::Result<i64> {
    let timestamp = raw["timestamp"]
        .as_str()
        .or_else(|| raw["payload"]["timestamp"].as_str())
        .context("Kiro approval record has no timestamp")?;
    Ok(chrono::DateTime::parse_from_rfc3339(timestamp)?.timestamp_millis())
}
