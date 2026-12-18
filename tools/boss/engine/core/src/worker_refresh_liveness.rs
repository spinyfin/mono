//! Shared process/session death decision for the live-status loop.
//!
//! [`evaluate_with_observer`] is the policy predicate behind
//! [`crate::live_status_loop::TranscriptPathResolver::worker_can_refresh`].
//! It applies the same confirmed-death rule as `stale_worker_sweep`:
//! an observed pane exit, or inferred tmux absence whose durable PID is
//! gone. Inferred death with a live PID skips this refresh without fencing
//! hooks or tearing down the status loop.
//!
//! Concrete runtime observations (`WorkDb`, tmux terminal inspection, and
//! durable PID probing) are injected via [`WorkerRefreshObserver`] so this
//! module compiles without depending on `boss-engine-runtime`.

use async_trait::async_trait;
use boss_engine_live_worker_state::LiveWorkerStateRegistry;

/// Whether the live-status loop may refresh, should skip this cycle, or
/// must stop because death is confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRefreshPermit {
    /// Worker is live (or was just revived). Refresh is allowed.
    Refresh,
    /// Inferred death with a live PID. Skip this cycle; keep the loop.
    SkipThisCycle,
    /// Confirmed death. The per-slot loop should park until revival.
    Stop,
}

/// Result of one liveness evaluation, including whether the registry
/// changed enough to broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerRefreshOutcome {
    pub permit: WorkerRefreshPermit,
    pub broadcast: bool,
}

/// Minimal execution record facts needed by [`evaluate_with_observer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshExecutionSnapshot {
    pub is_terminal: bool,
    pub started_epoch: Option<i64>,
}

/// Result of inspecting the worker's terminal/pane liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshTerminalObservation {
    /// Confirmed death (observed pane exit, or inferred death corroborated by
    /// a non-live durable PID).
    ConfirmedDead,
    /// Inferred tmux death whose durable PID is still alive.
    InferredDeadWithLivePid,
    /// Terminal inspection confirmed the worker's session and pane are alive.
    Alive,
    /// No terminal observation was available (no inspector, no tmux identity,
    /// or probe error).
    Unavailable,
}

/// Result of probing the worker's durable OS process after corroborating
/// against recent live-registry activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshProcessObservation {
    /// Durable process probe confirmed the process is gone.
    Gone,
    /// Process is alive or unknown (cannot confirm death).
    NotGone,
}

/// Runtime-supplied liveness observations consumed by [`evaluate_with_observer`].
#[async_trait]
pub trait WorkerRefreshObserver: Send + Sync {
    /// Read whether the execution is terminal and when it started.
    fn execution_snapshot(&self, run_id: &str) -> Option<RefreshExecutionSnapshot>;

    /// Inspect terminal/pane liveness when a terminal inspector is available.
    async fn inspect_terminal(&self, run_id: &str) -> RefreshTerminalObservation;

    /// Probe the durable worker process and corroborate against `live_states`.
    fn probe_process(
        &self,
        live_states: &LiveWorkerStateRegistry,
        run_id: &str,
        started_epoch: Option<i64>,
    ) -> RefreshProcessObservation;
}

/// Decide whether `run_id` may receive a live-status refresh.
///
/// Mutates the registry: confirmed death fences the slot, and an `Alive`
/// inspection restores activity from the semantic checkpoint. Inferred
/// death with a live PID skips the refresh without fencing or changing
/// activity; the stale-worker sweep owns that reversible display.
pub async fn evaluate_with_observer(
    live_states: &LiveWorkerStateRegistry,
    observer: &dyn WorkerRefreshObserver,
    run_id: &str,
) -> WorkerRefreshOutcome {
    let execution = observer.execution_snapshot(run_id);
    if execution.is_some_and(|execution| execution.is_terminal) {
        let changed = live_states.mark_terminated(run_id);
        return WorkerRefreshOutcome {
            permit: WorkerRefreshPermit::Stop,
            broadcast: changed,
        };
    }
    match observer.inspect_terminal(run_id).await {
        RefreshTerminalObservation::ConfirmedDead => {
            let changed = live_states.mark_terminated(run_id);
            return WorkerRefreshOutcome {
                permit: WorkerRefreshPermit::Stop,
                broadcast: changed,
            };
        }
        RefreshTerminalObservation::InferredDeadWithLivePid => {
            // Live PID: do not tear down the loop or freeze the slot.
            // The stale-worker sweep owns the reversible exited display.
            return WorkerRefreshOutcome {
                permit: WorkerRefreshPermit::SkipThisCycle,
                broadcast: false,
            };
        }
        RefreshTerminalObservation::Alive => {
            let revived = live_states.revive_from_liveness_inference(run_id);
            return WorkerRefreshOutcome {
                permit: WorkerRefreshPermit::Refresh,
                broadcast: revived,
            };
        }
        RefreshTerminalObservation::Unavailable => {}
    }
    let started_epoch = execution.and_then(|execution| execution.started_epoch);
    if observer.probe_process(live_states, run_id, started_epoch) == RefreshProcessObservation::Gone {
        let changed = live_states.mark_terminated(run_id);
        return WorkerRefreshOutcome {
            permit: WorkerRefreshPermit::Stop,
            broadcast: changed,
        };
    }
    WorkerRefreshOutcome {
        permit: WorkerRefreshPermit::Refresh,
        broadcast: false,
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use boss_engine_live_worker_state::{
        ApplyEventOutcome, LiveSpawnRouting, LiveWorkerStateRegistry, ReadoptionEvidence, iso8601_utc,
    };
    use boss_protocol::{WorkItemBinding, WorkerActivity, WorkerEvent};

    use super::*;

    struct ScriptedObserver {
        execution: Option<RefreshExecutionSnapshot>,
        terminal: RefreshTerminalObservation,
        process: RefreshProcessObservation,
    }

    impl ScriptedObserver {
        fn running() -> Self {
            Self {
                execution: Some(RefreshExecutionSnapshot {
                    is_terminal: false,
                    started_epoch: Some(1_000),
                }),
                terminal: RefreshTerminalObservation::Unavailable,
                process: RefreshProcessObservation::NotGone,
            }
        }
    }

    #[async_trait]
    impl WorkerRefreshObserver for ScriptedObserver {
        fn execution_snapshot(&self, _run_id: &str) -> Option<RefreshExecutionSnapshot> {
            self.execution
        }

        async fn inspect_terminal(&self, _run_id: &str) -> RefreshTerminalObservation {
            self.terminal
        }

        fn probe_process(
            &self,
            _live_states: &LiveWorkerStateRegistry,
            _run_id: &str,
            _started_epoch: Option<i64>,
        ) -> RefreshProcessObservation {
            self.process
        }
    }

    fn dead_pid() -> i32 {
        4_194_303
    }

    fn register_working(states: &LiveWorkerStateRegistry, slot: u8, execution_id: &str, work_item_id: &str, pid: i32) {
        states.register_spawn(
            slot,
            execution_id,
            "claude-opus-4-7",
            pid,
            Some(WorkItemBinding {
                work_item_id: work_item_id.to_owned(),
                work_item_name: "chore".to_owned(),
                execution_id: execution_id.to_owned(),
            }),
        );
        states.apply_event(
            slot,
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({}),
            },
        );
        states.apply_event(
            slot,
            &WorkerEvent::PostToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({}),
                tool_response: serde_json::json!({}),
            },
        );
    }

    #[tokio::test]
    async fn terminal_execution_stops_and_fences() {
        let execution_id = "exec-terminal";
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-terminal", dead_pid());
        let observer = ScriptedObserver {
            execution: Some(RefreshExecutionSnapshot {
                is_terminal: true,
                started_epoch: Some(1_000),
            }),
            ..ScriptedObserver::running()
        };
        let outcome = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Stop);
        assert!(outcome.broadcast);
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Terminated);
        assert!(states.is_observed_dead(execution_id));
    }

    #[tokio::test]
    async fn pane_exit_is_confirmed_death_even_with_a_live_pid() {
        let execution_id = "exec-pane-exit";
        let pid = std::process::id() as i32;
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-pane-exit", pid);
        let observer = ScriptedObserver {
            terminal: RefreshTerminalObservation::ConfirmedDead,
            ..ScriptedObserver::running()
        };
        let outcome = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Stop);
        assert!(outcome.broadcast);
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Terminated);
        assert!(states.is_observed_dead(execution_id));
    }

    #[tokio::test]
    async fn inferred_death_with_live_pid_skips_without_fencing() {
        let execution_id = "exec-inferred";
        let pid = std::process::id() as i32;
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-inferred", pid);
        let observer = ScriptedObserver {
            terminal: RefreshTerminalObservation::InferredDeadWithLivePid,
            ..ScriptedObserver::running()
        };
        let outcome = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::SkipThisCycle);
        assert!(!outcome.broadcast);
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Working);
        assert!(
            !states.is_observed_dead(execution_id),
            "a live PID must not set the permanent hook fence"
        );
    }

    #[tokio::test]
    async fn alive_inspection_revives_a_fenced_slot() {
        let execution_id = "exec-revive";
        let pid = std::process::id() as i32;
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-revive", pid);
        assert!(states.mark_terminated(execution_id));
        assert!(states.is_observed_dead(execution_id));
        let observer = ScriptedObserver {
            terminal: RefreshTerminalObservation::Alive,
            ..ScriptedObserver::running()
        };
        let outcome = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Refresh);
        assert!(outcome.broadcast);
        assert!(!states.is_observed_dead(execution_id));
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Working);
    }

    #[tokio::test]
    async fn alive_inspection_does_not_override_a_driver_session_end() {
        let execution_id = "exec-session-end";
        let pid = std::process::id() as i32;
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-session-end", pid);
        states.apply_event(
            1,
            &WorkerEvent::SessionEnd {
                session_id: "s".into(),
                reason: "exit".into(),
            },
        );
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Terminated);
        // A wrapper shell outliving the agent CLI keeps the pane alive.
        let observer = ScriptedObserver {
            terminal: RefreshTerminalObservation::Alive,
            ..ScriptedObserver::running()
        };
        let _ = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(
            states.get(1).unwrap().activity,
            WorkerActivity::Terminated,
            "pane presence must not override the hook stream's SessionEnd"
        );
    }

    #[tokio::test]
    async fn gone_pid_without_recent_hooks_stops_and_fences() {
        let execution_id = "exec-gone-pid";
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-gone-pid", dead_pid());
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        states.set_last_event_at_for_test(1, iso8601_utc(now - 200));
        let observer = ScriptedObserver {
            process: RefreshProcessObservation::Gone,
            ..ScriptedObserver::running()
        };
        let outcome = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Stop);
        assert!(outcome.broadcast);
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Terminated);
        assert!(states.is_observed_dead(execution_id));
    }

    #[tokio::test]
    async fn live_pid_allows_refresh() {
        let execution_id = "exec-live-pid";
        let pid = std::process::id() as i32;
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, execution_id, "work-live-pid", pid);
        let observer = ScriptedObserver::running();
        let outcome = evaluate_with_observer(&states, &observer, execution_id).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Refresh);
        assert!(!outcome.broadcast);
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Working);
    }

    #[test]
    fn same_run_readoption_clears_the_fence_and_accepts_a_tool_event() {
        let states = LiveWorkerStateRegistry::new();
        states.register_spawn(4, "exec-revive", "codex", 42, None);
        states.apply_event(
            4,
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({}),
            },
        );
        assert!(states.mark_terminated("exec-revive"));
        assert_eq!(
            states.apply_sequenced_event(
                4,
                Some(1),
                &WorkerEvent::PostToolUse {
                    session_id: "s".into(),
                    tool_name: "Bash".into(),
                    tool_input: serde_json::json!({}),
                    tool_response: serde_json::json!({}),
                },
            ),
            ApplyEventOutcome::ObservedDead,
        );
        states.register_readoption(
            4,
            "exec-revive",
            "codex",
            42,
            None,
            false,
            LiveSpawnRouting::none(),
            ReadoptionEvidence::LiveShellPid,
        );
        assert!(!states.is_observed_dead("exec-revive"));
        assert_eq!(states.get(4).unwrap().activity, WorkerActivity::Working);
        assert_eq!(
            states.apply_sequenced_event(
                4,
                Some(2),
                &WorkerEvent::PreToolUse {
                    session_id: "s".into(),
                    tool_name: "Read".into(),
                    tool_input: serde_json::json!({}),
                },
            ),
            ApplyEventOutcome::Applied { changed: true },
        );
        assert_eq!(states.get(4).unwrap().activity, WorkerActivity::Working);
        assert_eq!(states.get(4).unwrap().current_tool.as_deref(), Some("Read"));
    }
}
