//! Native parent-turn correlation, shared by progress and terminal controls.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct TurnLedger {
    pub turns: BTreeMap<String, u64>,
    pub ended: BTreeSet<String>,
    pub active: Option<String>,
    pub stops: BTreeSet<String>,
}

impl TurnLedger {
    /// A generation is allocated only once for a native parent turn id. Hooks
    /// never allocate or settle generations; their native records corroborate.
    pub fn observe(&mut self, payload: &Value) -> anyhow::Result<bool> {
        let kind = payload["type"].as_str().unwrap_or_default();
        if !matches!(kind, "turn_start" | "turn_end" | "ContextualHookInvoked") {
            return Ok(false);
        }
        let Some(turn) = payload["turnId"].as_str().filter(|id| !id.is_empty()) else {
            if matches!(kind, "turn_start" | "turn_end") {
                bail!("Kiro native {kind} has no turn id");
            }
            return Ok(false);
        };
        match kind {
            "turn_start" if !self.turns.contains_key(turn) => {
                ensure!(
                    self.active.is_none(),
                    "Kiro parent turns overlap without a recorded boundary"
                );
                self.turns.insert(turn.to_owned(), self.turns.len() as u64 + 1);
                self.active = Some(turn.to_owned());
                Ok(true)
            }
            "turn_end" if !self.ended.contains(turn) => {
                ensure!(
                    self.active.as_deref() == Some(turn),
                    "Kiro boundary does not match the active generation"
                );
                ensure!(payload["stopReason"].is_string(), "Kiro boundary has no stop reason");
                self.ended.insert(turn.to_owned());
                self.active = None;
                Ok(true)
            }
            "ContextualHookInvoked" if matches!(payload["name"].as_str(), Some("Stop" | "boss-Stop")) => {
                // A late Stop is linked only to the turn named in its native
                // record. The session-only socket callback supplies no such link.
                if self.turns.contains_key(turn) {
                    self.stops.insert(turn.to_owned());
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    pub fn settled(&self) -> bool {
        !self.turns.is_empty() && self.active.is_none() && self.ended.len() == self.turns.len()
    }
}

pub(super) fn is_parent_record(raw: &Value, parent: &str) -> bool {
    // Native messages inherit identity from the bound session directory. An
    // explicit identity, when present, must agree; never attach a child file.
    [&raw["sessionId"], &raw["payload"]["sessionId"]]
        .into_iter()
        .filter(|id| !id.is_null())
        .all(|id| id.as_str() == Some(parent))
}

pub(super) fn record_key(raw: &Value) -> String {
    raw["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| boss_engine_codex_hook_trust::sha256_hex_prefixed(raw.to_string().as_bytes()))
}
