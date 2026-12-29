//! The two-hour token-verified auto-reap and the recheck that must block it.

use super::*;

// ─── the two-hour token-verified auto-reap ──────────────────────────────

/// Once a `Rich`, tmux-confirmed-live, `Working` slot's idle checkpoint
/// clears the LONGER two-hour auto-reap bar too, and a fresh recheck
/// (identity + semantic evidence) immediately before acting reconfirms
/// it, the sweep does not stop at an attention — it destructively reaps:
/// recovery backup, orphan + audit, driver teardown, the token-verified
/// tmux reap, cube-lease + slot release, and a coordinator kick.
struct ReadoptionDuringStopReaper {
    db: Arc<WorkDb>,
    inner: ReleasingReaper,
}

#[async_trait]
impl StaleWorkerReaper for ReadoptionDuringStopReaper {
    async fn reap_worker(&self, execution_id: &str) {
        assert!(self.db.worker_stop_recorded(execution_id).unwrap());
        assert!(
            self.db
                .readopt_inferred_terminal_execution(execution_id, "live hook mid-stop", None)
                .is_err()
        );
        self.inner.reap_worker(execution_id).await;
    }
}

#[tokio::test]
async fn two_hour_idle_tmux_worker_is_auto_reaped() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let claimed_before = coordinator.worker_pool().claimed_execution_ids().await;
    assert!(claimed_before.contains(&execution_id));

    let reaper = Arc::new(ReadoptionDuringStopReaper {
        db: db.clone(),
        inner: ReleasingReaper {
            coordinator: coordinator.clone(),
            live_states: live_states.clone(),
            slot_id: 1,
            reaped: StdMutex::new(Vec::new()),
        },
    });
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = StaticTerminalInspector(live_terminal(0));
    let hold_registry = HoldRegistry::new();
    let cube = RecordingCube::default();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &cube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(
        outcome.reaped, 1,
        "a worker past both thresholds, reconfirmed on recheck, must be auto-reaped"
    );
    assert_eq!(
        outcome.genuinely_stuck, 0,
        "a successful auto-reap must not also count as a stuck attention"
    );
    assert_eq!(outcome.auto_reap_aborted, 0);
    // Teardown is proven, but this fixture has no recovery pointer or
    // inspectable workspace: nothing can be preserved, which is reported, and
    // the lease is still returned by the inferred-death reap.
    assert_eq!(cube.force_release_calls(), ["lease-1"]);
    assert_eq!(db.get_execution(&execution_id).unwrap().cube_lease_id.as_deref(), None);
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(items.iter().any(|item| item.kind == "preserved_work_needs_inspection"));
    assert!(
        items
            .iter()
            .all(|item| item.kind != crate::workspace_lease_release::LEASE_UNRELEASED_ATTENTION_KIND)
    );

    let exec = db.get_execution(&execution_id).unwrap();
    assert_eq!(exec.status, ExecutionStatus::Orphaned);
    let reason = exec.last_error.clone().unwrap();
    assert!(reason.starts_with("stale-worker-auto-reap:"));
    assert!(db.worker_stop_recorded(&execution_id).unwrap());
    assert!(
        db.readopt_inferred_terminal_execution(&execution_id, "late hook after teardown", None)
            .is_err()
    );
    assert!(
        db.mark_execution_orphaned(&execution_id, "pane-death: unknown cause")
            .is_err()
    );
    assert_eq!(
        db.get_execution(&execution_id).unwrap().last_error.as_deref(),
        Some(reason.as_str())
    );

    let claimed_after = coordinator.worker_pool().claimed_execution_ids().await;
    assert!(
        !claimed_after.contains(&execution_id),
        "pool slot must be released after the auto-reap",
    );

    // The production-shaped reaper released bookkeeping itself; the
    // sweep's guarded cleanup did not fabricate another free signal.
    assert_eq!(reaper.inner.reaped.lock().unwrap().as_slice(), [execution_id.as_str()],);
    assert_eq!(live_states.snapshot().len(), 0);

    let events = sink.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].stage, "stale_worker_reconcile");
    assert_eq!(events[0].outcome, "ok");
    assert_eq!(events[0].work_item_id.as_deref(), Some(work_item_id.as_str()));
    assert_eq!(events[0].details["auto_reap"], true);

    let item = db.get_work_item(&work_item_id).unwrap();
    let desc = match &item {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.description.clone(),
        _ => panic!("expected chore"),
    };
    assert!(!desc.contains("[engine-reconcile]"), "got: {desc:?}");
    let audit = reconciliation_audit(&db, &work_item_id);
    assert!(audit.contains("[engine-reconcile]"), "got: {audit:?}");
    assert!(audit.contains("auto-reaped"), "got: {audit:?}");

    let open_items: Vec<_> = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.kind == STALE_WORKER_ATTENTION_KIND && item.status == "open")
        .collect();
    assert!(
        open_items.is_empty(),
        "an auto-reap must resolve any open stale_worker attention: {open_items:?}",
    );
}

/// Terminal inspector whose first call reports the pane alive and whose
/// SECOND call — the auto-reap token-verified recheck run immediately
/// before the destructive kill — reports the tmux identity as dead.
/// Models the session dying, or its spawn token no longer matching,
/// between this pass's initial classification and the recheck.
struct DiesOnRecheckInspector {
    calls: StdMutex<u32>,
}

#[async_trait]
impl WorkerTerminalInspector for DiesOnRecheckInspector {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            Ok(Some(live_terminal(0)))
        } else {
            Ok(Some(TerminalLiveness::Dead {
                session_name: "boss-worker-test".to_owned(),
                evidence: DeadPaneEvidence::SpawnTokenMismatch,
            }))
        }
    }
}

/// Terminal inspector whose first call reports the pane alive and whose
/// SECOND call — the recheck — fails outright, modeling a tmux command
/// erroring (e.g. the server becoming unreachable) at the worst possible
/// moment.
struct FailsOnRecheckInspector {
    calls: StdMutex<u32>,
}

#[async_trait]
impl WorkerTerminalInspector for FailsOnRecheckInspector {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            Ok(Some(live_terminal(0)))
        } else {
            Err(anyhow::anyhow!("tmux probe failed on recheck"))
        }
    }
}

/// Terminal inspector that always reports the pane alive, but whose
/// SECOND call — the recheck — first injects a fresh driver event (a
/// tool going in flight) into `live_states` as a side effect, modeling a
/// worker that resumed real work between this pass's initial
/// classification and the just-in-time recheck.
struct InjectsActivityOnRecheckInspector<'a> {
    live_states: &'a LiveWorkerStateRegistry,
    slot_id: u8,
    calls: StdMutex<u32>,
}

/// Places an operator hold exactly during the identity recheck, exercising
/// the destructive action's just-in-time hold gate rather than the initial
/// per-slot hold check.
struct HoldsOnRecheckInspector<'a> {
    hold_registry: &'a HoldRegistry,
    execution_id: &'a str,
    calls: StdMutex<u32>,
}

#[async_trait]
impl WorkerTerminalInspector for HoldsOnRecheckInspector<'_> {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            self.hold_registry
                .hold(self.execution_id, Some("operator attached".to_owned()), 0);
        }
        Ok(Some(live_terminal(0)))
    }
}

/// Makes the reap's orphan write fail after initial classification but before
/// destructive teardown, by terminalizing the execution during the recheck.
struct TerminalizesOnRecheckInspector<'a> {
    db: &'a WorkDb,
    execution_id: &'a str,
    calls: StdMutex<u32>,
}

#[async_trait]
impl WorkerTerminalInspector for TerminalizesOnRecheckInspector<'_> {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            self.db
                .mark_execution_orphaned(self.execution_id, "test terminalizes during recheck")
                .unwrap();
        }
        Ok(Some(live_terminal(0)))
    }
}

#[async_trait]
impl<'a> WorkerTerminalInspector for InjectsActivityOnRecheckInspector<'a> {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            drive_to_working_tool_in_flight(self.live_states, self.slot_id);
        }
        Ok(Some(live_terminal(0)))
    }
}

/// If the tmux identity re-verified immediately before the kill no
/// longer matches (session dead / spawn-token mismatch), the auto-reap
/// aborts — it does not trust the identity established earlier in the
/// same pass. The candidate falls back to the ordinary non-destructive
/// attention.
#[tokio::test]
async fn auto_reap_recheck_identity_change_blocks_the_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = DiesOnRecheckInspector {
        calls: StdMutex::new(0),
    };
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(outcome.reaped, 0, "an identity change on recheck must block the reap");
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(
        outcome.genuinely_stuck, 1,
        "the aborted attempt falls back to the ordinary stuck attention"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
}

/// A failed tmux probe on the recheck must never be treated as
/// confirmation to proceed — it blocks the reap.
#[tokio::test]
async fn auto_reap_recheck_probe_error_blocks_the_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = FailsOnRecheckInspector {
        calls: StdMutex::new(0),
    };
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(outcome.reaped, 0, "a probe failure on recheck must block the reap");
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
}

/// A tool going in flight between this pass's initial classification and
/// the just-in-time recheck must block the reap — the recheck re-reads
/// semantic evidence fresh rather than trusting the earlier snapshot.
#[tokio::test]
async fn auto_reap_recheck_in_flight_tool_blocks_the_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = InjectsActivityOnRecheckInspector {
        live_states: &live_states,
        slot_id: 1,
        calls: StdMutex::new(0),
    };
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "new activity discovered on recheck must block the reap"
    );
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
}

#[tokio::test]
async fn auto_reap_recheck_new_hold_blocks_the_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);
    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let hold_registry = HoldRegistry::new();
    let inspector = HoldsOnRecheckInspector {
        hold_registry: &hold_registry,
        execution_id: &execution_id,
        calls: StdMutex::new(0),
    };
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
}

#[tokio::test]
async fn auto_reap_orphan_write_failure_falls_back_to_stuck_attention() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);
    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let hold_registry = HoldRegistry::new();
    let inspector = TerminalizesOnRecheckInspector {
        db: db.as_ref(),
        execution_id: &execution_id,
        calls: StdMutex::new(0),
    };
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator,
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(outcome.genuinely_stuck, 1);
    assert!(reaper.reaped().is_empty());
}

/// Terminal inspector that always reports the pane alive, but whose
/// SECOND call — the recheck — first refreshes the checkpoint's
/// `progress_at` to "now" while leaving the tool condition `Idle`,
/// modeling a fresh driver event (a `PostToolUse` that doesn't put a
/// tool in flight) landing between this pass's initial classification
/// and the just-in-time recheck.
struct RefreshesProgressOnRecheckInspector<'a> {
    live_states: &'a LiveWorkerStateRegistry,
    slot_id: u8,
    calls: StdMutex<u32>,
}

#[async_trait]
impl<'a> WorkerTerminalInspector for RefreshesProgressOnRecheckInspector<'a> {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            self.live_states.seed_semantic_progress(
                self.slot_id,
                &SemanticProgressCheckpoint {
                    tool_condition: SemanticToolCondition::Idle,
                    turn_condition: crate::semantic_progress::SemanticTurnCondition::Unknown,
                    progress_at: iso8601_utc(boss_engine_utils::epoch_time::now_epoch_secs()),
                },
            );
        }
        Ok(Some(live_terminal(0)))
    }
}

/// A fresh driver event that refreshes the checkpoint (still `Idle`, not
/// in flight) between this pass's initial classification and the
/// just-in-time recheck must block the reap — the recheck re-reads the
/// checkpoint fresh rather than trusting the (by-then-stale) evidence
/// the initial classification saw. Uses real, positive thresholds
/// (rather than this file's `ALWAYS_STALE`/`NEVER_STALE` sign-flip
/// convention) because this case turns on actual checkpoint age:
/// [`LiveWorkerStateRegistry::seed_semantic_progress`] is used instead
/// of the `apply_event`-driven helpers so the initial checkpoint can be
/// stamped genuinely old.
#[tokio::test]
async fn auto_reap_recheck_new_driver_event_blocks_the_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    live_states.seed_semantic_progress(
        1,
        &SemanticProgressCheckpoint {
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: crate::semantic_progress::SemanticTurnCondition::Unknown,
            progress_at: iso8601_utc(now - 10_000),
        },
    );
    live_states.set_activity_for_test(1, WorkerActivity::Working);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = RefreshesProgressOnRecheckInspector {
        live_states: &live_states,
        slot_id: 1,
        calls: StdMutex::new(0),
    };
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: 200,
            auto_reap_threshold_secs: 500,
        },
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "a fresh driver event discovered on recheck must block the reap"
    );
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
}

/// Terminal inspector that always reports the pane alive, but whose
/// SECOND call — the recheck — resets the checkpoint's tool condition to
/// durably `Unknown`, modeling a driver state reset landing between this
/// pass's initial classification and the just-in-time recheck.
struct ResetsToUnknownOnRecheckInspector<'a> {
    live_states: &'a LiveWorkerStateRegistry,
    slot_id: u8,
    calls: StdMutex<u32>,
}

#[async_trait]
impl<'a> WorkerTerminalInspector for ResetsToUnknownOnRecheckInspector<'a> {
    async fn inspect(&self, _execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            self.live_states
                .set_semantic_tool_condition_for_test(self.slot_id, SemanticToolCondition::Unknown);
        }
        Ok(Some(live_terminal(0)))
    }
}

/// A tool condition that reverts to durably `Unknown` between this pass's
/// initial classification and the just-in-time recheck must block the
/// reap — there is no evidence a tool is *not* in flight, so the
/// recheck's reclassification reads degraded evidence, never `Stale`.
#[tokio::test]
async fn auto_reap_recheck_unknown_tool_condition_blocks_the_reap() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = ResetsToUnknownOnRecheckInspector {
        live_states: &live_states,
        slot_id: 1,
        calls: StdMutex::new(0),
    };
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "a tool condition reverting to Unknown on recheck must block the reap"
    );
    assert_eq!(outcome.auto_reap_aborted, 1);
    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
}

/// A hold placed on the execution blocks the two-hour auto-reap exactly
/// like it blocks the ordinary 30-minute non-destructive path — the hold
/// check runs before any classification at all, so the candidate never
/// even reaches the auto-reap attempt.
#[tokio::test]
async fn held_worker_past_the_auto_reap_threshold_is_not_reaped() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let hold_registry = HoldRegistry::new();
    hold_registry.hold(&execution_id, Some("debugging by hand".to_owned()), 0);

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = StaticTerminalInspector(live_terminal(0));
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: ALWAYS_STALE,
        },
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "a held worker must never be auto-reaped, however stale it looks"
    );
    assert_eq!(outcome.held_skipped, 1);
    assert_eq!(
        outcome.auto_reap_aborted, 0,
        "a hold short-circuits before classification (and so the auto-reap attempt) is even reached"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(
        coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&execution_id),
        "a held worker's slot must remain claimed",
    );
    assert!(reaper.reaped().is_empty());
}

#[tokio::test]
async fn genuinely_stuck_default_thresholds_escalate_instead_of_skipping() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    live_states.seed_semantic_progress(
        1,
        &SemanticProgressCheckpoint {
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: crate::semantic_progress::SemanticTurnCondition::InTurn,
            progress_at: iso8601_utc(now - DEFAULT_STALE_THRESHOLD_SECS - 60),
        },
    );
    live_states.set_activity_for_test(1, WorkerActivity::Working);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(ReleasingReaper {
        coordinator: coordinator.clone(),
        live_states: live_states.clone(),
        slot_id: 1,
        reaped: StdMutex::new(Vec::new()),
    });
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = StaticTerminalInspector(live_terminal(0));
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: DEFAULT_STALE_THRESHOLD_SECS,
            auto_reap_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
        },
    )
    .await;

    assert_eq!(outcome.reaped, 1, "genuinely_stuck must escalate, not skip");
    assert_eq!(outcome.genuinely_stuck, 0);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Orphaned
    );
    let events = sink.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].stage, "stale_worker_reconcile");
    assert_eq!(events[0].outcome, "ok");
    assert_eq!(events[0].details["auto_reap"], true);
}

#[tokio::test]
async fn kill_switch_off_restores_legacy_two_hour_auto_reap_threshold() {
    let (dir, db) = open_db();
    let flags = crate::feature_flags::FeatureFlagsStore::new(dir.path().join("flags.json"));
    flags.set("hung_wait_probe_retry_escalate", false).unwrap();

    let resolved = effective_auto_reap_threshold_secs(DEFAULT_AUTO_REAP_THRESHOLD_SECS, Some(&flags));
    assert_eq!(resolved, LEGACY_AUTO_REAP_THRESHOLD_SECS);

    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "legacy threshold chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    live_states.seed_semantic_progress(
        1,
        &SemanticProgressCheckpoint {
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: crate::semantic_progress::SemanticTurnCondition::InTurn,
            progress_at: iso8601_utc(now - DEFAULT_STALE_THRESHOLD_SECS - 60),
        },
    );
    live_states.set_activity_for_test(1, WorkerActivity::Working);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(ReleasingReaper {
        coordinator: coordinator.clone(),
        live_states: live_states.clone(),
        slot_id: 1,
        reaped: StdMutex::new(Vec::new()),
    });
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = StaticTerminalInspector(live_terminal(0));
    let hold_registry = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        Some(&inspector),
        coordinator.clone(),
        sink.as_ref(),
        StaleWorkerSweepControls {
            reaper: reaper.as_ref(),
            hold_registry: &hold_registry,
            cube_client: &NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: DEFAULT_STALE_THRESHOLD_SECS,
            auto_reap_threshold_secs: resolved,
        },
    )
    .await;

    assert_eq!(outcome.reaped, 0, "legacy 2h threshold must not reap at 31m");
    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped.lock().unwrap().is_empty());
}
