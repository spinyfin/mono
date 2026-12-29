use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use boss_protocol::{WorkItemBinding, WorkerEvent};

use super::*;
use crate::dispatch_events::RecordingDispatchEventSink;
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::test_support::*;
use crate::work::{
    DeclareDurableWaitInput, DurableWaitState, ExecutionGuardrailEventKind, ExecutionStatus, StaleReapCleanupStage,
    StaleReapPath, stale_reap_event_key,
};

const ALWAYS_STALE: i64 = -120;

fn register_slot(live_states: &LiveWorkerStateRegistry, slot_id: u8, execution_id: &str, work_item_id: &str) {
    live_states.register_spawn(
        slot_id,
        execution_id,
        "claude-opus-4-7",
        std::process::id() as i32,
        Some(WorkItemBinding {
            work_item_id: work_item_id.to_owned(),
            work_item_name: "guardrail test chore".to_owned(),
            execution_id: execution_id.to_owned(),
        }),
    );
}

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

struct StaticInspector(TerminalLiveness);

#[async_trait]
impl WorkerTerminalInspector for StaticInspector {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        Ok(Some(self.0.clone()))
    }
}

/// Returns `Alive` on the first inspect and `Err` on the recheck, aborting auto-reap.
struct FlakyRecheckInspector {
    calls: AtomicUsize,
}

#[async_trait]
impl WorkerTerminalInspector for FlakyRecheckInspector {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Some(TerminalLiveness::Alive {
                session_name: "boss-worker-flaky".to_owned(),
                window_activity_epoch_secs: Some(0),
                pane_current_command: None,
            }))
        } else {
            Err(anyhow::anyhow!("recheck tmux probe failed"))
        }
    }
}

struct CleanReaper {
    reaped: StdMutex<Vec<String>>,
}

impl CleanReaper {
    fn new() -> Self {
        Self {
            reaped: StdMutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl StaleWorkerReaper for CleanReaper {
    async fn reap_worker(&self, execution_id: &str) {
        self.reaped.lock().unwrap().push(execution_id.to_owned());
    }
}

struct FailingCleanupReaper {
    detail: &'static str,
}

#[async_trait]
impl StaleWorkerReaper for FailingCleanupReaper {
    async fn reap_worker(&self, _execution_id: &str) {}

    async fn reap_worker_with_outcome(&self, _execution_id: &str) -> StaleReapCleanupOutcome {
        StaleReapCleanupOutcome::Failed {
            detail: self.detail.to_owned(),
        }
    }
}

struct OkCube;

crate::stub_cube_client! { OkCube {
    async fn force_release_lease(&self, _lease_id: &str, _: Option<&str>) -> anyhow::Result<()> {
        Ok(())
    }
} }

struct FailingCube;

crate::stub_cube_client! { FailingCube {
    async fn force_release_lease(&self, _lease_id: &str, _: Option<&str>) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("cube daemon unreachable"))
    }
} }

#[tokio::test]
async fn tmux_auto_reap_persists_one_stale_reap_event_and_cancels_unexpired_wait() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "auto-reap guardrail");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();

    // Active unexpired wait on the execution should be cancelled when reaped, not expired.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    db.record_declared_wait(
        DeclareDurableWaitInput::builder()
            .execution_id(&execution_id)
            .reason("long build")
            .declared_at_epoch(now)
            .expires_at_epoch(now + 3_600)
            .granted_secs(3_600)
            .build(),
    )
    .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let inspector = StaticInspector(TerminalLiveness::Alive {
        session_name: "boss-worker-auto".to_owned(),
        window_activity_epoch_secs: Some(0),
        pane_current_command: None,
    });
    let reaper = CleanReaper::new();
    let hold_registry = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();
    let cube = OkCube;

    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold_registry,
            cube_client: &cube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;
    assert_eq!(outcome.reaped, 1);

    // Even if a slot were somehow seen again, a second sweep produces zero new events.
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);
    let second = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold_registry,
            cube_client: &cube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;
    assert_eq!(second.reaped, 0);

    let events = db.list_execution_guardrail_events(&execution_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::StaleReap);
    assert_eq!(events[0].event_key, stale_reap_event_key(&execution_id));
    assert_eq!(events[0].reap_path, Some(StaleReapPath::TmuxAutoReap));

    let waits = db.list_durable_waits_for_execution(&execution_id).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].state, DurableWaitState::Cancelled);
    assert_eq!(waits[0].end_reason.as_deref(), Some("execution_orphaned"));
}

#[tokio::test]
async fn cadence_fallback_reap_persists_one_stale_reap_event() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "cadence guardrail");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    let reaper = CleanReaper::new();
    let hold_registry = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();

    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator,
        &sink,
        &reaper,
        &hold_registry,
        ALWAYS_STALE,
    )
    .await;
    assert_eq!(outcome.reaped, 1);

    let events = db.list_execution_guardrail_events(&execution_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::StaleReap);
    assert_eq!(events[0].reap_path, Some(StaleReapPath::CadenceFallback));
}

#[tokio::test]
async fn dead_tmux_pane_reap_does_not_count_as_stale_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "dead pane");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    let inspector = StaticInspector(TerminalLiveness::Dead {
        session_name: "boss-worker-dead".to_owned(),
        evidence: DeadPaneEvidence::PaneExited {
            pane_dead_status: Some("1".to_owned()),
        },
    });
    let reaper = CleanReaper::new();
    let hold_registry = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();

    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold_registry,
            cube_client: &OkCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;
    assert_eq!(outcome.dead, 1);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Orphaned
    );
    assert!(
        db.list_execution_guardrail_events(&execution_id).unwrap().is_empty(),
        "observed process death must not be counted as a stale-worker reap"
    );
}

#[tokio::test]
async fn aborted_auto_reap_persists_zero_stale_reap_events() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "aborted auto-reap");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    let inspector = FlakyRecheckInspector {
        calls: AtomicUsize::new(0),
    };
    let reaper = CleanReaper::new();
    let hold_registry = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();

    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold_registry,
            cube_client: &OkCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;
    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert!(db.list_execution_guardrail_events(&execution_id).unwrap().is_empty());
}

#[tokio::test]
async fn failed_pane_teardown_preserves_lease_and_allows_readoption() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "cleanup failure guardrail");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();

    db.set_run_shell_pid_for_execution(&execution_id, i64::from(std::process::id()))
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    let inspector = StaticInspector(TerminalLiveness::Alive {
        session_name: "boss-worker-fail-cleanup".to_owned(),
        window_activity_epoch_secs: Some(0),
        pane_current_command: None,
    });
    let reaper = FailingCleanupReaper {
        detail: "pane_teardown_unconfirmed",
    };
    let hold_registry = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();

    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold_registry,
            cube_client: &FailingCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;
    assert_eq!(outcome.reaped, 0);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().cube_lease_id.as_deref(),
        Some("lease-1")
    );
    assert!(!db.worker_stop_recorded(&execution_id).unwrap());
    assert!(
        db.readopt_inferred_terminal_execution(&execution_id, "surviving worker", None)
            .is_ok()
    );

    let events = db.list_execution_guardrail_events(&execution_id).unwrap();
    let stale_reaps: Vec<_> = events
        .iter()
        .filter(|e| e.event_kind == ExecutionGuardrailEventKind::StaleReap)
        .collect();
    let cleanup_failures: Vec<_> = events
        .iter()
        .filter(|e| e.event_kind == ExecutionGuardrailEventKind::StaleReapCleanupFailed)
        .collect();

    assert_eq!(stale_reaps.len(), 1, "reap decision must count exactly once");
    assert_eq!(
        cleanup_failures.len(),
        1,
        "failed teardown must not attempt lease release: {cleanup_failures:?}"
    );
    assert!(
        cleanup_failures
            .iter()
            .any(|e| e.cleanup_stage == Some(StaleReapCleanupStage::PaneTeardown))
    );
    assert!(
        cleanup_failures
            .iter()
            .all(|e| e.cleanup_stage != Some(StaleReapCleanupStage::LeaseRelease))
    );

    let summary = db
        .summarize_guardrail_events_for_executions(std::slice::from_ref(&execution_id))
        .unwrap();
    assert_eq!(summary.stale_reap_events, 1);
    assert_eq!(summary.stale_reap_executions, 1);
    assert_eq!(summary.stale_reap_cleanup_failure_events, 1);
}

#[tokio::test]
async fn lease_cleanup_failure_after_confirmed_teardown_is_reported() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "cleanup failure guardrail");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    let inspector = StaticInspector(TerminalLiveness::Alive {
        session_name: "boss-worker-fail-cleanup".to_owned(),
        window_activity_epoch_secs: Some(0),
        pane_current_command: None,
    });
    let reaper = CleanReaper::new();
    let hold_registry = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();

    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold_registry,
            cube_client: &FailingCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;
    assert_eq!(outcome.reaped, 1);

    let events = db.list_execution_guardrail_events(&execution_id).unwrap();
    let stale_reaps: Vec<_> = events
        .iter()
        .filter(|e| e.event_kind == ExecutionGuardrailEventKind::StaleReap)
        .collect();
    let cleanup_failures: Vec<_> = events
        .iter()
        .filter(|e| e.event_kind == ExecutionGuardrailEventKind::StaleReapCleanupFailed)
        .collect();

    assert_eq!(stale_reaps.len(), 1, "reap decision must count exactly once");
    assert_eq!(
        cleanup_failures.len(),
        1,
        "lease release failure must be recorded: {cleanup_failures:?}"
    );
    assert!(
        cleanup_failures
            .iter()
            .all(|e| e.cleanup_stage != Some(StaleReapCleanupStage::PaneTeardown))
    );
    assert!(
        cleanup_failures
            .iter()
            .any(|e| e.cleanup_stage == Some(StaleReapCleanupStage::LeaseRelease))
    );

    let summary = db
        .summarize_guardrail_events_for_executions(std::slice::from_ref(&execution_id))
        .unwrap();
    assert_eq!(summary.stale_reap_events, 1);
    assert_eq!(summary.stale_reap_executions, 1);
    assert_eq!(summary.stale_reap_cleanup_failure_events, 1);
}
