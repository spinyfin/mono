//! Outstanding calls, keyed by session and provider call id. Legacy events
//! without ids match one call by name/input; they never clear every sibling.

use super::semantic_progress::SemanticToolCondition;
use boss_protocol::WorkerEvent;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct OpenTools {
    calls: Vec<OpenCall>,
    closed: HashSet<(String, String)>,
    reset_seq: Option<u64>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct OpenCall {
    session: String,
    id: Option<String>,
    name: String,
    input: serde_json::Value,
    yielded: bool,
    seq: Option<u64>,
}

impl OpenTools {
    pub(super) fn clear(&mut self) {
        self.calls.clear();
        self.closed.clear();
    }

    pub(super) fn end_earlier_turn(&mut self, seq: u64) {
        self.calls.retain(|call| call.seq.is_some_and(|started| started > seq));
        self.reset_seq = Some(self.reset_seq.unwrap_or_default().max(seq));
    }

    pub(super) fn current_tool(&self) -> Option<String> {
        self.calls
            .iter()
            .rev()
            .find(|call| !call.yielded)
            .or_else(|| self.calls.last())
            .map(|call| call.name.clone())
    }

    pub(super) fn condition(&self) -> Option<SemanticToolCondition> {
        if self.calls.iter().any(|call| !call.yielded) {
            Some(SemanticToolCondition::InFlight)
        } else if !self.calls.is_empty() {
            Some(SemanticToolCondition::Yielded)
        } else {
            None
        }
    }

    pub(super) fn apply(&mut self, event: &WorkerEvent, id: Option<&str>, seq: Option<u64>) {
        if seq.zip(self.reset_seq).is_some_and(|(seq, reset)| seq <= reset) {
            return;
        }
        match event {
            WorkerEvent::PreToolUse {
                session_id,
                tool_name,
                tool_input,
            } => {
                if let Some(id) = id
                    && (self.closed.contains(&(session_id.clone(), id.to_owned()))
                        || self
                            .calls
                            .iter()
                            .any(|call| call.session == *session_id && call.id.as_deref() == Some(id)))
                {
                    return;
                }
                self.calls.push(OpenCall {
                    session: session_id.clone(),
                    id: id.map(str::to_owned),
                    name: tool_name.clone(),
                    input: tool_input.clone(),
                    yielded: false,
                    seq,
                });
            }
            WorkerEvent::PostToolUse {
                session_id,
                tool_name,
                tool_input,
                ..
            } => {
                let index = if let Some(id) = id {
                    self.closed.insert((session_id.clone(), id.to_owned()));
                    self.calls
                        .iter()
                        .position(|call| call.session == *session_id && call.id.as_deref() == Some(id))
                } else {
                    self.calls
                        .iter()
                        .position(|call| {
                            call.session == *session_id
                                && call.id.is_none()
                                && call.name == *tool_name
                                && call.input == *tool_input
                        })
                        .or_else(|| {
                            self.calls.iter().position(|call| {
                                call.session == *session_id && call.id.is_none() && call.name == *tool_name
                            })
                        })
                };
                if let Some(index) = index {
                    self.calls.remove(index);
                }
            }
            WorkerEvent::ToolPoll {
                session_id,
                awaiting_model,
            } => {
                // Old emitters have no identity. Their poll refers to the most
                // recently announced call, preserving the single-call contract.
                if let Some(call) = self
                    .calls
                    .iter_mut()
                    .rev()
                    .find(|call| call.session == *session_id && id.is_none_or(|id| call.id.as_deref() == Some(id)))
                {
                    call.yielded = *awaiting_model;
                }
            }
            WorkerEvent::UserPromptSubmit { .. } | WorkerEvent::Stop { .. } => {
                self.clear();
                self.reset_seq = seq;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HookOrigin, LiveSpawnRouting, LiveWorkerStateRegistry, ReadoptionEvidence};

    fn tool(name: &str, post: bool) -> WorkerEvent {
        if post {
            WorkerEvent::PostToolUse {
                session_id: "session".into(),
                tool_name: name.into(),
                tool_input: serde_json::Value::Null,
                tool_response: serde_json::Value::Null,
            }
        } else {
            WorkerEvent::PreToolUse {
                session_id: "session".into(),
                tool_name: name.into(),
                tool_input: serde_json::Value::Null,
            }
        }
    }

    fn apply(reg: &LiveWorkerStateRegistry, name: &str, id: &str, seq: u64, post: bool) {
        reg.apply_tool_hook_event(
            1,
            HookOrigin {
                ingress_seq: Some(seq),
                ..HookOrigin::default()
            },
            &tool(name, post),
            Some(id),
        );
    }

    #[test]
    fn parallel_completion_keeps_sibling_and_readoption_preserves_progress() {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "grok", 42, None);
        apply(&reg, "todo_write", "A", 1, false);
        apply(&reg, "run_terminal_command", "B", 2, false);
        apply(&reg, "todo_write", "A", 3, true);
        let before = reg.get(1).unwrap();
        assert_eq!(before.current_tool.as_deref(), Some("run_terminal_command"));
        assert_eq!(
            reg.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::InFlight
        );
        reg.register_readoption(
            1,
            "run",
            "grok",
            42,
            None,
            false,
            LiveSpawnRouting::none(),
            ReadoptionEvidence::LiveShellPid,
        );
        assert_eq!(reg.get(1).unwrap(), before);
        apply(&reg, "run_terminal_command", "B", 4, true);
        assert!(reg.get(1).unwrap().current_tool.is_none());
        assert_eq!(
            reg.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::Idle
        );
    }

    #[test]
    fn same_name_calls_and_duplicate_or_unknown_results_do_not_close_siblings() {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "claude", 42, None);
        apply(&reg, "Bash", "A", 1, false);
        apply(&reg, "Bash", "B", 2, false);
        for (id, seq) in [("unknown", 3), ("A", 4), ("A", 5)] {
            apply(&reg, "Bash", id, seq, true);
        }
        assert_eq!(reg.get(1).unwrap().current_tool.as_deref(), Some("Bash"));
        apply(&reg, "Bash", "B", 6, true);
        assert!(reg.get(1).unwrap().current_tool.is_none());
    }

    #[test]
    fn out_of_order_boundaries_reconcile_each_call_without_resurrecting_completed_calls() {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "grok", 42, None);
        apply(&reg, "Bash", "B", 2, false);
        apply(&reg, "Read", "A", 1, false);
        apply(&reg, "Read", "A", 3, true);
        assert_eq!(reg.get(1).unwrap().current_tool.as_deref(), Some("Bash"));
        apply(&reg, "Read", "C", 5, true);
        apply(&reg, "Read", "C", 4, false);
        apply(&reg, "Bash", "B", 6, true);
        assert!(reg.get(1).unwrap().current_tool.is_none());
    }

    #[test]
    fn a_poll_only_yields_the_call_in_its_own_session() {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "codex", 42, None);
        apply(&reg, "Bash", "A", 1, false);
        for (session, expected) in [
            ("other-session", SemanticToolCondition::InFlight),
            ("session", SemanticToolCondition::Yielded),
        ] {
            reg.apply_tool_hook_event(
                1,
                HookOrigin::default(),
                &WorkerEvent::ToolPoll {
                    session_id: session.into(),
                    awaiting_model: true,
                },
                Some("A"),
            );
            assert_eq!(reg.semantic_progress_for_slot(1).unwrap().tool_condition, expected);
        }
    }

    #[test]
    fn yielded_sibling_does_not_hide_a_blocking_call() {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "codex", 42, None);
        apply(&reg, "Bash", "A", 1, false);
        apply(&reg, "Read", "B", 2, false);
        reg.apply_tool_hook_event(
            1,
            HookOrigin::default(),
            &WorkerEvent::ToolPoll {
                session_id: "session".into(),
                awaiting_model: true,
            },
            Some("A"),
        );
        assert_eq!(
            reg.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::InFlight
        );
        apply(&reg, "Read", "B", 3, true);
        assert_eq!(
            reg.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::Yielded
        );
    }
}
