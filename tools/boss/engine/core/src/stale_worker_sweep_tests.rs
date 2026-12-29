use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use boss_protocol::{WorkItemBinding, WorkerActivity, WorkerEvent};

use super::*;
use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::RecordingDispatchEventSink;
use crate::driver::ProgressFidelity;
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::semantic_progress::SemanticProgressCheckpoint;
use crate::sweep_loop::SweepOutcome;
use crate::test_support::*;
use crate::work::ExecutionStatus;

#[path = "worker_death_regression_tests.rs"]
mod worker_death_regression_tests;

#[path = "stale_worker_sweep_classification_tests.rs"]
mod classification_tests;

#[path = "stale_worker_sweep_reap_and_attention_tests.rs"]
mod reap_and_attention_tests;

#[path = "stale_worker_sweep_reap_guard_tests.rs"]
mod reap_guard_tests;

#[path = "stale_worker_sweep_auto_reap_tests.rs"]
mod auto_reap_tests;

#[path = "stale_worker_sweep_awake_tests.rs"]
mod awake_tests;

#[path = "stale_worker_sweep_terminal_inspector_tests.rs"]
mod terminal_inspector_tests;

fn reconciliation_audit(db: &WorkDb, id: &str) -> String {
    db.list_task_field_audit(id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == crate::work::RECONCILIATION_PROPERTY)
        .map(|row| row.detail.unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

// A staleness threshold whose cutoff lands in the *future*, so any
// `last_event_at` stamped "now" by `apply_event` compares as stale.
// This lets us exercise the staleness branch deterministically
// without a way to backdate the in-memory `last_event_at`.
const ALWAYS_STALE: i64 = -120;
// A threshold whose cutoff is an hour in the past, so a just-stamped
// event is comfortably fresh.
const NEVER_STALE: i64 = 3_600;

/// Records every `reap_worker` call and, at reap time, snapshots
/// whether the execution's pool slot is still claimed. The production
/// reaper (`ServerState::release_worker_pane`) kills the OS process
/// tree and frees the slot; this stub only records, leaving the
/// sweep's own `release_worker_and_kick` to free the slot — so the
/// "still claimed at reap time" snapshot proves the reap ran BEFORE
/// the slot/lease was released (defect 2's ordering requirement).
struct RecordingReaper {
    coordinator: Arc<ExecutionCoordinator>,
    reaped: StdMutex<Vec<(String, bool)>>,
}

/// Records cube lease releases made by the auto-reap path; every other cube
/// operation is unreachable from this sweep.
#[derive(Default)]
struct RecordingCube {
    force_releases: StdMutex<Vec<String>>,
}

impl RecordingCube {
    fn force_release_calls(&self) -> Vec<String> {
        self.force_releases.lock().unwrap().clone()
    }
}

crate::stub_cube_client! { RecordingCube {
    async fn force_release_lease(&self, lease_id: &str, _: Option<&str>) -> anyhow::Result<()> {
        self.force_releases.lock().unwrap().push(lease_id.to_owned());
        Ok(())
    }
} }

impl RecordingReaper {
    fn new(coordinator: Arc<ExecutionCoordinator>) -> Self {
        Self {
            coordinator,
            reaped: StdMutex::new(Vec::new()),
        }
    }

    /// `(execution_id, slot_still_claimed_at_reap)` for each reap.
    fn reaped(&self) -> Vec<(String, bool)> {
        self.reaped.lock().unwrap().clone()
    }
}

struct StaticTerminalInspector(TerminalLiveness);

#[async_trait]
impl WorkerTerminalInspector for StaticTerminalInspector {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        Ok(Some(self.0.clone()))
    }
}

/// A terminal inspector that always fails the probe — models a tmux
/// command erroring (e.g. the server is unreachable). The sweep must
/// treat this as "unknown", never as "dead".
struct FailingTerminalInspector;

#[async_trait]
impl WorkerTerminalInspector for FailingTerminalInspector {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        Err(anyhow::anyhow!("tmux probe failed"))
    }
}

#[async_trait]
impl StaleWorkerReaper for RecordingReaper {
    async fn reap_worker(&self, execution_id: &str) {
        let still_claimed = self
            .coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(execution_id);
        self.reaped
            .lock()
            .unwrap()
            .push((execution_id.to_owned(), still_claimed));
    }
}

/// Mirrors the production pane reaper's bookkeeping: it frees both the live
/// entry and pool claim while tearing down the pane, before the sweep's
/// guarded shared cleanup runs.
struct ReleasingReaper {
    coordinator: Arc<ExecutionCoordinator>,
    live_states: Arc<LiveWorkerStateRegistry>,
    slot_id: u8,
    reaped: StdMutex<Vec<String>>,
}

#[async_trait]
impl StaleWorkerReaper for ReleasingReaper {
    async fn reap_worker(&self, execution_id: &str) {
        self.live_states.release_slot(self.slot_id);
        self.coordinator
            .release_worker_and_kick(&worker_id_for_slot(self.slot_id), execution_id, None)
            .await;
        self.reaped.lock().unwrap().push(execution_id.to_owned());
    }
}

/// Mirrors a production pane reaper whose awaited release hands slot 1 to a
/// new run that registers live state before the sweep's own tail runs.
struct ReplacingReaper {
    coordinator: Arc<ExecutionCoordinator>,
    live_states: Arc<LiveWorkerStateRegistry>,
}

#[async_trait]
impl StaleWorkerReaper for ReplacingReaper {
    async fn reap_worker(&self, execution_id: &str) {
        self.live_states.release_slot_for_run(execution_id);
        self.coordinator
            .release_worker_and_kick(&worker_id_for_slot(1), execution_id, None)
            .await;
        assert!(
            self.coordinator
                .worker_pool()
                .claim_worker("replacement", None)
                .await
                .is_some()
        );
        register_slot(&self.live_states, 1, "replacement", "replacement-item");
        self.coordinator.scheduling_active().store(true, Ordering::Release);
        self.coordinator.scheduling_pending().store(false, Ordering::Release);
    }
}

// ─── helpers ─────────────────────────────────────────────────────────────

fn register_slot(live_states: &LiveWorkerStateRegistry, slot_id: u8, execution_id: &str, work_item_id: &str) {
    live_states.register_spawn(
        slot_id,
        execution_id,
        "claude-opus-4-7",
        std::process::id() as i32,
        Some(WorkItemBinding {
            work_item_id: work_item_id.to_owned(),
            work_item_name: "test chore".to_owned(),
            execution_id: execution_id.to_owned(),
        }),
    );
}

/// Drive a slot to `Working` with NO tool in flight (a balanced
/// PreToolUse/PostToolUse pair). `last_event_at` is stamped "now".
fn drive_to_working_idle(live_states: &LiveWorkerStateRegistry, slot_id: u8) {
    live_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "s".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
        },
    );
    live_states.apply_event(
        slot_id,
        &WorkerEvent::PostToolUse {
            session_id: "s".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
            tool_response: serde_json::json!({}),
        },
    );
}

/// Drive a slot to `Working` WITH a tool in flight (PreToolUse only,
/// no balancing PostToolUse) — models a long foreground bazel build.
fn drive_to_working_tool_in_flight(live_states: &LiveWorkerStateRegistry, slot_id: u8) {
    live_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "s".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
        },
    );
}

/// A live tmux pane at an arbitrary `#{window_activity}` reading — a
/// value the classifier carries as a diagnostic only and never consults
/// for a health verdict.
fn live_terminal(window_activity_epoch_secs: i64) -> TerminalLiveness {
    TerminalLiveness::Alive {
        session_name: "boss-worker-test".to_owned(),
        window_activity_epoch_secs: Some(window_activity_epoch_secs),
        pane_current_command: None,
    }
}

#[path = "stale_worker_sweep_undeclared_tests.rs"]
mod undeclared_tests;
