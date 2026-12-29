//! Runtime observation adapter for [`boss_engine_live_status_runtime::worker_refresh_liveness`].
//!
//! Bridges `WorkDb`, [`crate::stale_worker_sweep`], and
//! [`crate::durable_liveness`] into [`WorkerRefreshObserver`] so the refresh
//! liveness state machine stays in `boss-engine-live-status-runtime` without
//! depending on `boss-engine-runtime`.

use async_trait::async_trait;

pub use boss_engine_live_status_runtime::worker_refresh_liveness::*;

use crate::durable_liveness::{self, WorkerProcess};
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::stale_worker_sweep::{TerminalLiveness, WorkerTerminalInspector, inferred_death_is_confirmed};
use crate::work::WorkDb;

/// Supplies runtime DB, tmux terminal, and durable-PID observations to
/// [`evaluate_with_observer`].
pub struct RuntimeWorkerRefreshObserver<'a> {
    work_db: &'a WorkDb,
    inspector: Option<&'a dyn WorkerTerminalInspector>,
    now_epoch_secs: i64,
}

impl<'a> RuntimeWorkerRefreshObserver<'a> {
    pub fn new(work_db: &'a WorkDb, inspector: Option<&'a dyn WorkerTerminalInspector>, now_epoch_secs: i64) -> Self {
        Self {
            work_db,
            inspector,
            now_epoch_secs,
        }
    }
}

#[async_trait]
impl WorkerRefreshObserver for RuntimeWorkerRefreshObserver<'_> {
    fn execution_snapshot(&self, run_id: &str) -> Option<RefreshExecutionSnapshot> {
        self.work_db
            .get_execution(run_id)
            .ok()
            .map(|execution| RefreshExecutionSnapshot {
                is_terminal: execution.status.is_terminal(),
                started_epoch: execution.started_epoch(),
            })
    }

    async fn inspect_terminal(&self, run_id: &str) -> RefreshTerminalObservation {
        let Some(inspector) = self.inspector else {
            return RefreshTerminalObservation::Unavailable;
        };
        match inspector.inspect(run_id).await {
            Ok(Some(TerminalLiveness::Dead { evidence, .. })) => {
                if inferred_death_is_confirmed(self.work_db, &evidence, run_id, self.now_epoch_secs) {
                    RefreshTerminalObservation::ConfirmedDead
                } else {
                    RefreshTerminalObservation::InferredDeadWithLivePid
                }
            }
            Ok(Some(TerminalLiveness::Alive { .. })) => RefreshTerminalObservation::Alive,
            Ok(None) | Err(_) => RefreshTerminalObservation::Unavailable,
        }
    }

    fn probe_process(
        &self,
        live_states: &LiveWorkerStateRegistry,
        run_id: &str,
        started_epoch: Option<i64>,
    ) -> RefreshProcessObservation {
        let process = durable_liveness::probe_execution_worker(self.work_db, run_id);
        let process = match started_epoch {
            Some(started) => {
                durable_liveness::corroborate_against_live_registry(
                    process,
                    live_states,
                    run_id,
                    started,
                    self.now_epoch_secs,
                )
                .0
            }
            None => WorkerProcess::Unknown,
        };
        if matches!(process, WorkerProcess::Gone { .. }) {
            RefreshProcessObservation::Gone
        } else {
            RefreshProcessObservation::NotGone
        }
    }
}

/// Decide whether `run_id` may receive a live-status refresh using runtime
/// `WorkDb`, optional tmux inspector, and durable PID observations.
pub async fn evaluate(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    inspector: Option<&dyn WorkerTerminalInspector>,
    run_id: &str,
    now_epoch_secs: i64,
) -> WorkerRefreshOutcome {
    let observer = RuntimeWorkerRefreshObserver::new(work_db, inspector, now_epoch_secs);
    evaluate_with_observer(live_states, &observer, run_id).await
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use boss_protocol::{WorkItemBinding, WorkerActivity, WorkerEvent};

    use super::*;
    use crate::live_worker_state::{LiveWorkerStateRegistry, iso8601_utc};
    use crate::stale_worker_sweep::{DeadPaneEvidence, TerminalLiveness};
    use crate::test_support::*;
    use crate::work::ExecutionStatus;

    struct StaticInspector(TerminalLiveness);

    #[async_trait]
    impl WorkerTerminalInspector for StaticInspector {
        async fn inspect(&self, _execution_id: &str) -> anyhow::Result<Option<TerminalLiveness>> {
            Ok(Some(self.0.clone()))
        }
    }

    fn dead_pid() -> i64 {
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
    async fn runtime_adapter_maps_terminal_db_pane_exit_inferred_death_and_pid_probes() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // Terminal DB row stops and fences.
        let terminal_item = create_active_chore(&db, &product_id, "terminal");
        let terminal_exec = create_spawned_execution(&db, &terminal_item, dead_pid());
        boss_work_db::test_support::force_execution_status_for_test(&db, &terminal_item, ExecutionStatus::Completed)
            .unwrap();
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, &terminal_exec, &terminal_item, dead_pid() as i32);
        let outcome = evaluate(&db, &states, None, &terminal_exec, now).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Stop);
        assert!(outcome.broadcast);

        // Observed pane exit is confirmed death even with a live PID; session
        // absence with a live PID skips the cycle without fencing.
        let live_item = create_active_chore(&db, &product_id, "live");
        let live_pid = i64::from(std::process::id());
        let live_exec = create_spawned_execution(&db, &live_item, live_pid);
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, &live_exec, &live_item, live_pid as i32);

        let absent = StaticInspector(TerminalLiveness::Dead {
            session_name: "missing".into(),
            evidence: DeadPaneEvidence::SessionAbsent,
        });
        let outcome = evaluate(&db, &states, Some(&absent), &live_exec, now).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::SkipThisCycle);
        assert!(!outcome.broadcast);
        assert!(!states.is_observed_dead(&live_exec));

        let exited = StaticInspector(TerminalLiveness::Dead {
            session_name: "boss-worker".into(),
            evidence: DeadPaneEvidence::PaneExited {
                pane_dead_status: Some("0".into()),
            },
        });
        let outcome = evaluate(&db, &states, Some(&exited), &live_exec, now).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Stop);
        assert!(outcome.broadcast);
        assert!(states.is_observed_dead(&live_exec));

        // Without a terminal inspector, a gone PID without recent hooks stops,
        // while a live PID refreshes.
        let gone_item = create_active_chore(&db, &product_id, "gone");
        let gone_exec = create_spawned_execution(&db, &gone_item, dead_pid());
        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, &gone_exec, &gone_item, dead_pid() as i32);
        states.set_last_event_at_for_test(1, iso8601_utc(now - 200));
        let outcome = evaluate(&db, &states, None, &gone_exec, now).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Stop);
        assert_eq!(states.get(1).unwrap().activity, WorkerActivity::Terminated);

        let states = LiveWorkerStateRegistry::new();
        register_working(&states, 1, &live_exec, &live_item, live_pid as i32);
        let outcome = evaluate(&db, &states, None, &live_exec, now).await;
        assert_eq!(outcome.permit, WorkerRefreshPermit::Refresh);
        assert!(!outcome.broadcast);
    }
}
