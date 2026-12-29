//! Outstanding calls, keyed by session and provider call id. Legacy events
//! without ids match one call by name/input; they never clear every sibling.

use super::semantic_progress::SemanticToolCondition;
use boss_protocol::WorkerEvent;
use std::collections::HashSet;

#[derive(Default, bon::Builder)]
#[builder(on(String, into), builder_type(vis = "pub(self)"), start_fn(vis = "pub(self)"))]
pub(super) struct OpenTools {
    calls: Vec<OpenCall>,
    closed: HashSet<(String, String)>,
    reset_seq: Option<u64>,
    /// After an engine restart the checkpoint restores `InFlight` without the
    /// call identities. Keep that condition until a turn or batch boundary so
    /// an unmatched `PostToolUse` cannot forget a still-running sibling.
    restored_in_flight: bool,
    restored_yielded: bool,
    /// Background launches already matched to a call, so a later poll of the
    /// same transcript row cannot claim a second one.
    backgrounded: HashSet<String>,
}

/// The transcript clock and hook ingestion round to whole seconds.
const LAUNCH_CLOCK_SLACK_SECS: i64 = 2;
/// How far a restored progress stamp may trail the background launch it is
/// matched to: the model's reaction to the launch can stamp progress after it.
const RESTORED_LAUNCH_SLACK_SECS: i64 = 120;

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct OpenCall {
    session: String,
    id: Option<String>,
    name: String,
    input: serde_json::Value,
    yielded: bool,
    #[builder(default)]
    backgrounded: bool,
    seq: Option<u64>,
    agent_id: Option<String>,
    started_at: Option<i64>,
}

impl OpenTools {
    pub(super) fn mark_restored_in_flight(&mut self) {
        self.restored_in_flight = true;
    }

    pub(super) fn mark_restored_yielded(&mut self) {
        self.restored_yielded = true;
    }

    pub(super) fn latest_main_call_id(&self) -> Option<String> {
        self.calls
            .iter()
            .rev()
            .find(|call| !call.yielded && call.agent_id.is_none())
            .and_then(|call| call.id.clone())
    }

    pub(super) fn has_open_main_call(&self) -> bool {
        self.calls.iter().any(|call| !call.yielded && call.agent_id.is_none())
    }

    pub(super) fn has_backgrounded_call(&self) -> bool {
        self.restored_yielded || self.calls.iter().any(|call| call.backgrounded)
    }

    /// Record when newly announced calls were ingested.
    pub(super) fn stamp_started(&mut self, now_epoch: i64) {
        for call in &mut self.calls {
            call.started_at.get_or_insert(now_epoch);
        }
    }

    /// Mark the call that `launch` moved to the background as yielded: the
    /// newest blocking call already open when the launch happened. A restored
    /// in-flight condition has no call identities, so retain a yielded marker,
    /// unless the worker has progressed well past the launch or the launch is a
    /// daemon, which may be far older than the restored call. Returns whether
    /// anything changed.
    pub(super) fn background(
        &mut self,
        launch: &str,
        launched_at: i64,
        daemon: bool,
        last_progress_at: Option<i64>,
    ) -> bool {
        if self.backgrounded.contains(launch) {
            return false;
        }
        let call = self.calls.iter_mut().rev().find(|call| {
            !call.yielded
                && call
                    .started_at
                    .is_some_and(|started| started <= launched_at + LAUNCH_CLOCK_SLACK_SECS)
        });
        if let Some(call) = call {
            call.yielded = true;
            call.backgrounded = true;
        } else if !daemon
            && self.restored_in_flight
            && last_progress_at.is_none_or(|at| at <= launched_at + RESTORED_LAUNCH_SLACK_SECS)
        {
            self.restored_in_flight = false;
            self.restored_yielded = true;
        } else {
            return false;
        }
        self.backgrounded.insert(launch.to_owned());
        true
    }

    pub(super) fn clear(&mut self) {
        self.calls.clear();
        self.closed.clear();
        self.restored_in_flight = false;
        self.restored_yielded = false;
    }

    pub(super) fn end_earlier_turn(&mut self, seq: u64) {
        self.restored_in_flight = false;
        self.restored_yielded = false;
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
        if self.calls.iter().any(|call| !call.yielded) || self.restored_in_flight {
            Some(SemanticToolCondition::InFlight)
        } else if !self.calls.is_empty() || self.restored_yielded {
            Some(SemanticToolCondition::Yielded)
        } else {
            None
        }
    }

    pub(super) fn apply(&mut self, event: &WorkerEvent, id: Option<&str>, seq: Option<u64>, agent_id: Option<&str>) {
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
                self.calls.push(
                    OpenCall::builder()
                        .session(session_id.clone())
                        .maybe_id(id.map(str::to_owned))
                        .name(tool_name.clone())
                        .input(tool_input.clone())
                        .yielded(false)
                        .maybe_seq(seq)
                        .maybe_agent_id(agent_id.map(str::to_owned))
                        .build(),
                );
            }
            WorkerEvent::PostToolBatch {
                session_id,
                agent_id: batch_agent,
            } => {
                let agent = batch_agent.as_deref().or(agent_id);
                if agent.is_none() {
                    self.restored_in_flight = false;
                    self.restored_yielded = false;
                }
                self.calls.retain(|call| {
                    call.session != *session_id
                        || call.agent_id.as_deref() != agent
                        || seq.zip(call.seq).is_some_and(|(end, start)| start > end)
                });
            }
            WorkerEvent::PostToolUse {
                session_id,
                tool_name,
                tool_input,
                tool_response: _,
            } => {
                // A delayed result cannot close a call the worker started after
                // emitting it. Identity-bearing results still match by id: that
                // is the same call, reordered.
                let started_before_post =
                    |call: &OpenCall| seq.zip(call.seq).is_none_or(|(post_seq, started)| started <= post_seq);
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
                                && started_before_post(call)
                        })
                        .or_else(|| {
                            self.calls.iter().position(|call| {
                                call.session == *session_id
                                    && call.id.is_none()
                                    && call.name == *tool_name
                                    && started_before_post(call)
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
            None,
        );
    }

    #[test]
    fn denied_call_batch_closes_only_the_emitting_agents_calls() {
        let mut tools = OpenTools::default();
        let normalize = |name: &str, agent: &str| {
            boss_protocol::normalize_hook_event(&serde_json::json!({
                "session_id": "session", "hook_event_name": name,
                "agent_id": agent, "tool_name": "Bash", "tool_input": {}
            }))
            .unwrap()
        };
        tools.apply(&normalize("PreToolUse", "main"), Some("denied"), Some(1), Some("main"));
        tools.apply(
            &normalize("PreToolUse", "child"),
            Some("child-call"),
            Some(2),
            Some("child"),
        );
        tools.apply(&normalize("PreToolUse", "main"), Some("allowed"), Some(3), Some("main"));
        tools.apply(
            &normalize("PostToolUse", "main"),
            Some("allowed"),
            Some(4),
            Some("main"),
        );
        tools.apply(&normalize("PostToolBatch", "main"), None, Some(5), Some("main"));
        assert_eq!(tools.calls.len(), 1);
        assert_eq!(tools.calls[0].id.as_deref(), Some("child-call"));
        tools.apply(&normalize("PostToolBatch", "child"), None, Some(6), Some("child"));
        assert_eq!(tools.condition(), None);

        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "claude", 42, None);
        reg.apply_tool_hook_event(
            1,
            HookOrigin::default(),
            &normalize("PreToolUse", "main"),
            Some("denied"),
            Some("main"),
        );
        reg.apply_tool_hook_event(
            1,
            HookOrigin::default(),
            &normalize("PreToolUse", "main"),
            Some("allowed"),
            Some("main"),
        );
        reg.apply_tool_hook_event(
            1,
            HookOrigin::default(),
            &normalize("PostToolUse", "main"),
            Some("allowed"),
            Some("main"),
        );
        reg.apply_tool_hook_event(
            1,
            HookOrigin::default(),
            &normalize("PostToolBatch", "main"),
            None,
            Some("main"),
        );
        assert_eq!(
            reg.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::Idle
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
        assert!(before.last_event_at.is_some());
        assert!(before.last_tool_ended_at.is_some());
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
                None,
            );
            assert_eq!(reg.semantic_progress_for_slot(1).unwrap().tool_condition, expected);
        }
    }

    #[test]
    fn a_failed_call_closes_only_itself_and_a_late_idless_post_closes_its_match() {
        let reg = LiveWorkerStateRegistry::new();
        reg.register_spawn(1, "run", "claude", 42, None);
        apply(&reg, "Bash", "A", 1, false);
        apply(&reg, "Read", "B", 2, false);
        apply(&reg, "Bash", "A", 3, true);
        assert_eq!(reg.get(1).unwrap().current_tool.as_deref(), Some("Read"));
        assert_eq!(
            reg.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::InFlight
        );
        apply(&reg, "Read", "B", 4, true);
        assert!(reg.get(1).unwrap().current_tool.is_none());

        let unnamed = LiveWorkerStateRegistry::new();
        unnamed.register_spawn(1, "run", "claude", 42, None);
        for (name, seq, post) in [
            ("Write", 1, false),
            ("Edit", 2, false),
            ("Edit", 4, true),
            ("Write", 3, true),
        ] {
            unnamed.apply_tool_hook_event(
                1,
                HookOrigin {
                    ingress_seq: Some(seq),
                    ..HookOrigin::default()
                },
                &tool(name, post),
                None,
                None,
            );
        }
        assert!(unnamed.get(1).unwrap().current_tool.is_none());
        assert_eq!(
            unnamed.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::Idle
        );

        let later = LiveWorkerStateRegistry::new();
        later.register_spawn(1, "run", "claude", 42, None);
        later.apply_tool_hook_event(
            1,
            HookOrigin {
                ingress_seq: Some(10),
                ..HookOrigin::default()
            },
            &tool("Bash", false),
            None,
            None,
        );
        later.apply_tool_hook_event(
            1,
            HookOrigin {
                ingress_seq: Some(9),
                ..HookOrigin::default()
            },
            &tool("Bash", true),
            None,
            None,
        );
        assert_eq!(later.get(1).unwrap().current_tool.as_deref(), Some("Bash"));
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
            None,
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

    #[test]
    fn a_denied_call_closes_so_a_later_completion_can_leave_the_worker_idle() {
        let mut tools = OpenTools::default();
        tools.apply(&tool("Bash", false), Some("denied"), Some(1), None);
        tools.apply(&tool("Bash", true), Some("denied"), Some(2), None);
        tools.apply(&tool("Read", false), Some("allowed"), Some(3), None);
        tools.apply(&tool("Read", true), Some("allowed"), Some(4), None);
        assert_eq!(tools.condition(), None);
    }

    #[test]
    fn restored_in_flight_survives_an_unmatched_post_until_a_turn_boundary() {
        let mut tools = OpenTools::default();
        tools.mark_restored_in_flight();
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
        tools.apply(&tool("Bash", true), Some("A"), Some(1), None);
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
        tools.apply(
            &WorkerEvent::Stop {
                session_id: "session".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Completed,
            },
            None,
            Some(2),
            None,
        );
        assert_eq!(tools.condition(), None);

        let mut batch = OpenTools::default();
        batch.mark_restored_in_flight();
        batch.apply(
            &WorkerEvent::PostToolBatch {
                session_id: "session".into(),
                agent_id: None,
            },
            None,
            Some(1),
            None,
        );
        assert_eq!(batch.condition(), None);
    }

    #[test]
    fn a_restarted_inflight_checkpoint_keeps_a_sibling_after_an_unmatched_post() {
        let live = LiveWorkerStateRegistry::new();
        live.register_spawn(1, "run", "grok", 42, None);
        apply(&live, "todo_write", "A", 1, false);
        apply(&live, "run_terminal_command", "B", 2, false);
        let checkpoint = live.semantic_progress_for_slot(1).unwrap();
        assert_eq!(checkpoint.tool_condition, SemanticToolCondition::InFlight);

        let restarted = LiveWorkerStateRegistry::new();
        restarted.register_spawn(1, "run", "grok", 42, None);
        restarted.seed_semantic_progress(1, &checkpoint);
        assert_eq!(
            restarted.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::InFlight
        );
        apply(&restarted, "todo_write", "A", 3, true);
        assert_eq!(
            restarted.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::InFlight
        );
        restarted.apply_tool_hook_event(
            1,
            HookOrigin {
                ingress_seq: Some(4),
                ..HookOrigin::default()
            },
            &WorkerEvent::Stop {
                session_id: "session".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Completed,
            },
            None,
            None,
        );
        assert_eq!(
            restarted.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::Idle
        );
    }

    #[test]
    fn restored_call_survives_child_batch_but_not_a_late_main_stop() {
        let mut tools = OpenTools::default();
        tools.mark_restored_in_flight();
        tools.apply(
            &WorkerEvent::PostToolBatch {
                session_id: "session".into(),
                agent_id: Some("child".into()),
            },
            None,
            Some(2),
            Some("child"),
        );
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
        tools.apply(&tool("Read", false), Some("new-turn"), Some(4), None);
        tools.end_earlier_turn(3);
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
        tools.apply(&tool("Read", true), Some("new-turn"), Some(5), None);
        assert_eq!(tools.condition(), None);
    }

    #[test]
    fn a_background_launch_yields_only_the_call_that_started_it_and_only_once() {
        let mut tools = OpenTools::default();
        tools.apply(&tool("run_command", false), Some("first"), Some(1), None);
        tools.stamp_started(100);
        // A launch from before this call started belongs to an earlier one.
        assert!(!tools.background("earlier", 50, false, Some(100)));
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
        assert!(tools.background("task-1", 101, false, Some(100)));
        assert_eq!(tools.condition(), Some(SemanticToolCondition::Yielded));
        // The same launch is polled on every sweep and must not claim a later call.
        tools.apply(&tool("run_command", false), Some("second"), Some(2), None);
        tools.stamp_started(101);
        assert!(!tools.background("task-1", 101, false, Some(101)));
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
    }

    #[test]
    fn a_restored_call_is_yielded_only_by_a_launch_near_its_last_progress() {
        let mut tools = OpenTools::default();
        tools.mark_restored_in_flight();
        assert!(!tools.background("old-daemon", 100, false, Some(100 + RESTORED_LAUNCH_SLACK_SECS + 1)));
        assert_eq!(tools.condition(), Some(SemanticToolCondition::InFlight));
        assert!(tools.background("task-1", 500, false, Some(505)));
        assert_eq!(tools.condition(), Some(SemanticToolCondition::Yielded));
        tools.apply(&tool("Read", false), Some("read"), Some(1), None);
        tools.apply(&tool("Read", true), Some("read"), Some(2), None);
        assert_eq!(tools.condition(), Some(SemanticToolCondition::Yielded));
        tools.clear();
        assert_eq!(tools.condition(), None);
        assert!(!tools.has_backgrounded_call());
    }
}
