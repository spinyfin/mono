//! Native parent-turn correlation, shared by progress and terminal controls.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// KAS persists session_pause before turn_end. Cancellation can leave only the
/// first record, and recovered boundaries may carry executionId without turnId.
/// Both readers must recognize the same correlated terminal evidence.
pub(super) fn terminal_reason(payload: &Value) -> Option<&str> {
    match payload["type"].as_str()? {
        "turn_end" => payload["stopReason"].as_str(),
        "session_event" if payload["category"] == "session_pause" => match payload["context"]["status"].as_str()? {
            "aborted" => Some("cancelled"),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn turn_id(payload: &Value) -> Option<&str> {
    let identity = if payload["type"] == "session_event" {
        &payload["context"]
    } else {
        payload
    };
    identity["turnId"].as_str().or_else(|| identity["executionId"].as_str())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct TurnLedger {
    pub turns: BTreeMap<String, u64>,
    pub ended: BTreeSet<String>,
    pub active: Option<String>,
    #[serde(default)]
    pub execution_turns: BTreeMap<String, Option<String>>,
}

impl TurnLedger {
    /// A generation is allocated only once for a native parent turn id. Hooks
    /// never allocate or settle generations.
    pub fn observe(&mut self, payload: &Value) -> anyhow::Result<bool> {
        let kind = payload["type"].as_str().unwrap_or_default();
        let terminal = terminal_reason(payload).is_some();
        if !matches!(kind, "turn_start" | "turn_end") && !terminal {
            return Ok(false);
        }
        let Some(identity) = turn_id(payload).filter(|id| !id.is_empty()) else {
            if matches!(kind, "turn_start" | "turn_end") {
                bail!("Kiro native {kind} has no turn id");
            }
            return Ok(false);
        };
        let explicit_turn = if kind == "session_event" {
            payload["context"]["turnId"].as_str()
        } else {
            payload["turnId"].as_str()
        };
        // If Kiro reuses an execution across turns, an execution-only record
        // cannot tell a late boundary from the current turn's boundary.
        if explicit_turn.is_none() && self.execution_turns.get(identity) == Some(&None) {
            return Ok(false);
        }
        let turn = explicit_turn
            .or_else(|| self.execution_turns.get(identity).and_then(|turn| turn.as_deref()))
            .unwrap_or(identity)
            .to_owned();
        let turn = turn.as_str();
        if kind == "turn_end" {
            ensure!(terminal, "Kiro boundary has no stop reason");
        }
        match kind {
            "turn_start" if !self.turns.contains_key(turn) => {
                ensure!(
                    self.active.is_none(),
                    "Kiro parent turns overlap without a recorded boundary"
                );
                self.turns.insert(turn.to_owned(), self.turns.len() as u64 + 1);
                self.active = Some(turn.to_owned());
                if let Some(execution) = payload["executionId"].as_str() {
                    self.execution_turns
                        .entry(execution.to_owned())
                        .and_modify(|prior| {
                            if prior.as_deref() != Some(turn) {
                                *prior = None;
                            }
                        })
                        .or_insert_with(|| Some(turn.to_owned()));
                }
                Ok(true)
            }
            _ if terminal && !self.ended.contains(turn) => {
                if kind == "session_event" && self.active.as_deref() != Some(turn) {
                    return Ok(false);
                }
                ensure!(
                    self.active.as_deref() == Some(turn),
                    "Kiro boundary does not match the active generation"
                );
                self.ended.insert(turn.to_owned());
                self.active = None;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Replay explicit credit-refusal acknowledgements without inventing a
    /// native Stop event. Both the progress reader and input control use this.
    pub fn apply_credit_refusals(&mut self, run: &str) -> anyhow::Result<()> {
        self.apply_refused_turns(&Self::credit_refusals(run)?);
        Ok(())
    }

    pub fn credit_refusals(run: &str) -> anyhow::Result<BTreeSet<String>> {
        Ok(Self::credit_refusals_in_dir(&super::home::control_dir_for_run(run)?))
    }

    pub fn credit_refusals_in_dir(control_dir: &std::path::Path) -> BTreeSet<String> {
        let path = control_dir.join("credit-refused-turns.json");
        if super::home::check_private_entry(&path).is_err() {
            return BTreeSet::new();
        }
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn apply_refused_turns(&mut self, refused: &BTreeSet<String>) {
        if let Some(turn) = self.active.clone().filter(|turn| refused.contains(turn)) {
            self.ended.insert(turn);
            self.active = None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn non_cancelled_pauses_do_not_settle_a_turn() {
        for status in ["success", "failed", "waiting"] {
            let mut ledger = TurnLedger::default();
            ledger.observe(&json!({"type":"turn_start", "turnId":"turn"})).unwrap();
            assert!(
                !ledger
                    .observe(&json!({"type":"session_event", "category":"session_pause",
                "context":{"turnId":"turn", "status":status}}))
                    .unwrap()
            );
            assert_eq!(ledger.active.as_deref(), Some("turn"));
            assert!(!ledger.settled());
        }
    }

    #[test]
    fn execution_only_completion_cannot_settle_a_reused_execution() {
        let mut ledger = TurnLedger::default();
        for turn in ["old", "current"] {
            ledger
                .observe(&json!({"type":"turn_start", "turnId":turn, "executionId":"shared"}))
                .unwrap();
            if turn == "old" {
                ledger
                    .observe(&json!({"type":"turn_end", "turnId":turn, "stopReason":"end_turn"}))
                    .unwrap();
            }
        }
        assert!(
            !ledger
                .observe(&json!({"type":"session_event", "category":"session_pause",
            "context":{"executionId":"shared", "status":"aborted"}}))
                .unwrap()
        );
        assert_eq!(ledger.active.as_deref(), Some("current"));
        assert!(
            ledger
                .observe(&json!({"type":"session_event", "category":"session_pause",
            "context":{"executionId":"shared", "turnId":"current", "status":"aborted"}}))
                .unwrap()
        );
        assert!(ledger.settled());
    }
}
