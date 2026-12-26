//! Calls a driver moved to the background without reporting an end.

use crate::LiveWorkerStateRegistry;
use crate::semantic_progress::{SemanticToolCondition, SemanticTurnCondition};

impl LiveWorkerStateRegistry {
    /// A transcript-converted call, or a restored yielded call whose identity
    /// was lost. Keep it protected when the runtime switch is disabled.
    pub fn has_backgrounded_call(&self, slot: u8) -> bool {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&slot)
            .is_some_and(|entry| entry.meta.open_tools.has_backgrounded_call())
    }

    /// Mark the open calls of `run_id` that `launches` (a stable key, launch
    /// time and daemon flag each) moved to the background as yielded. Does not stamp progress:
    /// this is not evidence that the worker did anything. Returns the slot and
    /// resulting condition when the checkpoint changed and should be persisted.
    pub fn mark_tools_backgrounded(
        &self,
        run_id: &str,
        launches: &[(String, i64, bool)],
    ) -> Option<(u8, SemanticToolCondition)> {
        if launches.is_empty() {
            return None;
        }
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let (slot_id, entry) = guard.iter_mut().find(|(_, entry)| entry.state.run_id == run_id)?;
        let last_progress_at = entry
            .meta
            .semantic_progress_at
            .as_deref()
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch);
        // Legacy checkpoints have no turn evidence. Keep their foreground
        // condition so the two-hour silence bound survives restarts.
        if entry.meta.semantic_turn_condition == SemanticTurnCondition::Unknown {
            return None;
        }
        let mut changed = false;
        for (launch, launched_at, daemon) in launches {
            changed |= entry
                .meta
                .open_tools
                .background(launch, *launched_at, *daemon, last_progress_at);
        }
        if !changed {
            return None;
        }
        entry.meta.semantic_tool_condition = entry
            .meta
            .open_tools
            .condition()
            .expect("backgrounding retains an open call");
        entry.state.current_tool = entry.meta.open_tools.current_tool();
        Some((*slot_id, entry.meta.semantic_tool_condition))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HookOrigin;
    use boss_protocol::WorkerEvent;

    #[test]
    fn backgrounding_reports_the_blocking_sibling_and_then_yielded() {
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "agy", 0, None);
        for (name, at) in [("run_command", 1000), ("Read", 2000)] {
            registry.apply_hook_event(
                1,
                HookOrigin {
                    observed_at_ms: Some(at * 1000),
                    ..Default::default()
                },
                &WorkerEvent::PreToolUse {
                    session_id: "s".into(),
                    tool_name: name.into(),
                    tool_input: serde_json::Value::Null,
                },
            );
        }
        assert_eq!(
            registry.mark_tools_backgrounded("run", &[("build".into(), 1500, false)]),
            Some((1, SemanticToolCondition::InFlight))
        );
        registry.apply_event(
            1,
            &WorkerEvent::PostToolUse {
                session_id: "s".into(),
                tool_name: "Read".into(),
                tool_input: serde_json::Value::Null,
                tool_response: serde_json::Value::Null,
            },
        );
        assert_eq!(
            registry.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::Yielded
        );
    }
}
