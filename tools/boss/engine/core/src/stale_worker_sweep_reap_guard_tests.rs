//! Sweep passes that must not reap (fresh, tool in flight, held, reused slots,
//! exempt fidelity, live durable pid) and the reap-before-release ordering.

use super::*;

/// A `working` slot whose last hook is *recent* (within the
/// threshold) is left alone — the common healthy case.
#[tokio::test]
async fn fresh_worker_is_not_reaped() {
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
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        NEVER_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 0, "fresh worker must not be reaped");
    assert_eq!(outcome.fresh_skipped, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
}

/// A `working` slot WITH a tool in flight (e.g. a long foreground
/// bazel build) is never reaped even past the threshold — this is the
/// critical false-positive guard.
#[tokio::test]
async fn worker_with_tool_in_flight_is_not_reaped() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_tool_in_flight(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "a tool in flight (long foreground build) must never be reaped",
    );
    assert_eq!(outcome.tool_in_flight_skipped, 1);
    assert!(sink.events().await.is_empty());
}

/// A slot that is still `Spawning` (no working transition yet) is not
/// a candidate.
#[tokio::test]
async fn non_working_activity_is_skipped() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    // Left at Spawning — no events applied.

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.not_working_skipped, 1);
}

/// A stale-looking `working` slot whose execution started within the
/// grace window is skipped, guarding against racing a fresh dispatch.
#[tokio::test]
async fn recent_started_at_is_skipped() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    let execution_id = create_execution_started_now(&db, &work_item_id);

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 0, "grace period must prevent reaping fresh dispatches");
    assert_eq!(outcome.grace_skipped, 1);
}

/// Regression test (a) for the false-positive cancel: slot reuse.
///
/// Slot 1 was recycled — its live-state `run_id` now points at the
/// CURRENT execution, but its `last_event_at` still carries a PRIOR
/// run's (much older) timestamp, the recycled-slot attribution
/// artifact from the incident. The current execution started AFTER
/// that stale timestamp. Even at an always-stale threshold, the
/// reconciler must NOT reap: a hook timestamp predating the
/// execution's own `started_at` cannot be one of its events, so
/// staleness is un-evaluable and the (healthy) worker is left alone.
/// Without the event-attribution guard this slot would be reaped,
/// false-cancelling a live worker.
#[tokio::test]
async fn slot_reuse_stale_prior_event_is_not_reaped() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    // The CURRENT execution started 5 minutes ago (clears the grace
    // window) — `create_old_execution` stamps started_at to now-300.
    let execution_id = create_old_execution(&db, &work_item_id);
    let started_epoch = db
        .get_execution(&execution_id)
        .unwrap()
        .started_at
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);
    // The recycled slot carries a PRIOR run's last-event timestamp,
    // an hour before THIS execution even started — the exact
    // mis-attribution the incident hit (last_event_at "03:43:55Z"
    // predating the 06:24Z dispatch).
    live_states.set_last_event_at_for_test(1, iso8601_utc(started_epoch - 3_600));

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "a worker whose only 'staleness' is a recycled-slot prior-run timestamp must not be reaped",
    );
    assert_eq!(outcome.pre_start_event_skipped, 1);
    // Execution untouched, slot still claimed, no reap, no event.
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(
        coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&execution_id),
        "the healthy worker's slot must remain claimed",
    );
    assert!(
        reaper.reaped().is_empty(),
        "no process reap may fire for a healthy worker"
    );
    assert!(sink.events().await.is_empty());
}

/// Regression test (b): a legitimate reconcile-cancel must reap the
/// worker's process tree BEFORE the slot/lease is freed. The
/// recording reaper captures the pool slot as still-claimed at reap
/// time; combined with the slot being released by the end of the
/// pass, that pins the reap-before-release ordering the incident
/// required (lease freed while the process lived is what produced the
/// shared-workspace catastrophe).
#[tokio::test]
async fn reconcile_reaps_process_before_releasing_slot() {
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
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 1);
    // Exactly one reap, for this execution, observed while the slot
    // was STILL claimed → reap ran before the slot/lease release.
    assert_eq!(reaper.reaped(), vec![(execution_id.clone(), true)]);
    // …and by the end of the pass the slot is released.
    assert!(
        !coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&execution_id),
        "slot must be released after the reap",
    );
}

/// Coarse-fidelity slots are exempt from the cadence fallback only.
/// Terminal evidence still classifies them; this test has no inspector.
#[tokio::test]
async fn coarse_fidelity_slot_is_exempt_from_cadence_staleness_without_terminal_evidence() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    live_states.set_progress_fidelity(1, ProgressFidelity::Coarse);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 0, "a Coarse-fidelity slot must never be cadence-reaped");
    assert_eq!(outcome.fidelity_exempt_skipped, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
    assert!(sink.events().await.is_empty());
}

/// Minimal fidelity receives the same cadence-only exemption.
#[tokio::test]
async fn minimal_fidelity_slot_is_exempt_from_cadence_staleness_without_terminal_evidence() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    live_states.set_progress_fidelity(1, ProgressFidelity::Minimal);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(
        outcome.reaped, 0,
        "a Minimal-fidelity slot must never be cadence-reaped"
    );
    assert_eq!(outcome.fidelity_exempt_skipped, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
    assert!(sink.events().await.is_empty());
}

/// A slot with no declared fidelity (the default, and every existing
/// call site's behaviour) is treated as `Rich` and reaped exactly like
/// today — this is the "Claude's sweep behaviour must be unchanged"
/// requirement, pinned as a test.
#[tokio::test]
async fn unset_fidelity_defaults_to_rich_and_reaps_like_today() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);

    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    // No set_progress_fidelity call — this is the untouched default.
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;

    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(
        outcome.reaped, 1,
        "default (Rich) fidelity must reap exactly like before this change"
    );
    assert_eq!(
        outcome.fidelity_exempt_skipped, 0,
        "a Rich/default slot is judged, not exempted"
    );
}

/// A stale-looking `working` slot whose execution an operator has
/// explicitly held (`bossctl agents hold`) is never reaped, even past
/// the threshold — the auto-reap sweep must respect a hold.
#[tokio::test]
async fn held_worker_is_not_reaped() {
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
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        sink.as_ref(),
        reaper.as_ref(),
        &hold_registry,
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 0, "a held worker must never be reaped");
    assert_eq!(outcome.held_skipped, 1);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(
        coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&execution_id),
        "a held worker's slot must remain claimed",
    );
    assert!(reaper.reaped().is_empty(), "no process reap may fire for a held worker");
}

/// An inferred Dead verdict (session absent / token mismatch) must not
/// reap when durable_liveness still sees the recorded worker pid alive.
#[tokio::test]
async fn inferred_dead_skips_reap_when_durable_pid_is_alive() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    assert!(
        db.set_run_shell_pid_for_execution(&execution_id, i64::from(std::process::id()))
            .unwrap()
    );

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = StaticTerminalInspector(TerminalLiveness::Dead {
        session_name: "boss-worker-test".to_owned(),
        evidence: DeadPaneEvidence::SessionAbsent,
    });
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
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.dead_uncorroborated, 1);
    assert_eq!(outcome.dead, 0);
    assert_eq!(outcome.reaped, 0);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Running
    );
    assert!(reaper.reaped().is_empty());
}
