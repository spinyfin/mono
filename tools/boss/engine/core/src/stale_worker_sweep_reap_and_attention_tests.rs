//! Sweep passes that reap a stale worker or raise, resolve and route
//! attention from terminal evidence (stuck, dead, degraded, probe failure).

use super::*;

/// The core invariant: a `working`, tool-idle slot whose last hook is
/// older than the threshold has its execution orphaned, its pool slot
/// released, and a `stale_worker_reconcile` event emitted.
#[tokio::test]
async fn stale_idle_worker_is_reaped() {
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
    let claimed_before = coordinator.worker_pool().claimed_execution_ids().await;
    assert!(claimed_before.contains(&execution_id));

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

    assert_eq!(outcome.reaped, 1, "stale idle worker must be reaped");

    let exec = db.get_execution(&execution_id).unwrap();
    assert_eq!(exec.status, ExecutionStatus::Orphaned);

    let claimed_after = coordinator.worker_pool().claimed_execution_ids().await;
    assert!(
        !claimed_after.contains(&execution_id),
        "pool slot must be released after reap",
    );

    // Defect 2: the worker's process tree must be reaped, and the reap
    // must run BEFORE the pool slot / cube lease is released. The
    // recording reaper snapshots the slot as still-claimed at reap
    // time, which pins the reap-before-release ordering.
    assert_eq!(
        reaper.reaped(),
        vec![(execution_id.clone(), true)],
        "reconcile must reap the process tree before releasing the slot/lease",
    );

    let events = sink.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].stage, "stale_worker_reconcile");
    assert_eq!(events[0].outcome, "ok");
    assert_eq!(events[0].work_item_id.as_deref(), Some(work_item_id.as_str()));

    let item = db.get_work_item(&work_item_id).unwrap();
    let desc = match &item {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.description.clone(),
        _ => panic!("expected chore"),
    };
    assert!(!desc.contains("[engine-reconcile]"), "got: {desc:?}");
    let audit = reconciliation_audit(&db, &work_item_id);
    assert!(audit.contains("[engine-reconcile]"), "got: {audit:?}");
}

/// The cadence fallback's guarded release must leave a replacement that the
/// reaper's own release admitted into the same slot untouched.
#[tokio::test]
async fn cadence_reap_leaves_a_replacement_claim_and_live_state_in_place() {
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

    let reaper = ReplacingReaper {
        coordinator: coordinator.clone(),
        live_states: live_states.clone(),
    };
    let sink = RecordingDispatchEventSink::new();
    let outcome = run_one_pass(
        db.as_ref(),
        &live_states,
        coordinator.clone(),
        &sink,
        &reaper,
        &HoldRegistry::new(),
        ALWAYS_STALE,
    )
    .await;

    assert_eq!(outcome.reaped, 1);
    assert_eq!(
        coordinator.claim_holder(&worker_id_for_slot(1)).await.as_deref(),
        Some("replacement")
    );
    assert!(live_states.snapshot().iter().any(|s| s.run_id == "replacement"));
    assert!(
        !coordinator.scheduling_pending().load(Ordering::Acquire),
        "a no-op ownership miss must not kick dispatch or rescan active work"
    );
}

#[tokio::test]
async fn stuck_tmux_worker_raises_attention_without_reaping() {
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
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.genuinely_stuck, 1);
    assert_eq!(outcome.reaped, 0);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
    let attention = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .find(|item| item.kind == STALE_WORKER_ATTENTION_KIND)
        .expect("stuck worker must raise an attention item");
    assert!(
        attention
            .body_markdown
            .contains("tmux -S /state/boss/tmux.sock attach-session -t 'boss-worker-test'")
    );
}

/// A review-guide execution (`work_item_id` = comparison id) aged past the
/// sweep grace windows. Uses the dedicated constructor because the generic
/// `request_execution` path rejects comparison ids.
fn create_old_review_guide_execution(db: &WorkDb, comparison_id: &str) -> String {
    let execution = db
        .create_pr_review_guide_execution(comparison_id, "https://github.com/test/repo")
        .unwrap();
    let started_at = boss_engine_utils::epoch_time::now_epoch_secs() - 300;
    db.force_started_at_for_test(&execution.id, started_at).unwrap();
    execution.id
}

/// A stuck review-guide execution's work item is a `prgc_` comparison id. The
/// attention must land on the series root task, exactly as for a task run.
#[tokio::test]
async fn stuck_review_guide_worker_raises_attention_on_series_root_task() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "guide root");
    let (_series_id, comparison_id) = seed_review_guide_series(&db, &root);
    assert!(comparison_id.starts_with("prgc_"), "got {comparison_id}");
    let db = Arc::new(db);
    let execution_id = create_old_review_guide_execution(&db, &comparison_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &comparison_id);
    drive_to_working_idle(&live_states, 1);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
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
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.genuinely_stuck, 1);
    assert!(
        db.list_attention_items_for_work_item(&root)
            .unwrap()
            .iter()
            .any(|item| item.kind == STALE_WORKER_ATTENTION_KIND),
        "stuck review-guide run must raise a stale_worker attention on its series root task",
    );
}

/// The reap's audit line for a review-guide execution lands on the series
/// root task's description rather than failing on the comparison id.
#[tokio::test]
async fn stale_review_guide_worker_reap_appends_audit_to_series_root_task() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let root = create_active_chore(&db, &product_id, "guide root");
    let (_series_id, comparison_id) = seed_review_guide_series(&db, &root);
    let db = Arc::new(db);
    let execution_id = create_old_review_guide_execution(&db, &comparison_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &comparison_id);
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
    let desc = match db.get_work_item(&root).unwrap() {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.description,
        _ => panic!("expected chore"),
    };
    assert!(!desc.contains("[engine-reconcile]"), "got: {desc:?}");
    let audit = reconciliation_audit(&db, &root);
    assert!(audit.contains("[engine-reconcile]"), "got: {audit:?}");
    assert!(audit.contains(&execution_id), "got: {audit:?}");
}

/// A live tmux pane whose driver is below `Rich` fidelity raises the
/// degraded-evidence attention and never reaps.
#[tokio::test]
async fn live_tmux_coarse_fidelity_raises_degraded_evidence_without_reaping() {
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
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.fidelity_below_rich, 1);
    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.genuinely_stuck, 0);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
    let attention = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .find(|item| item.kind == STALE_WORKER_ATTENTION_KIND && item.status == "open")
        .expect("below-Rich live tmux worker must raise a degraded-evidence attention");
    assert!(
        attention.body_markdown.contains("Worker evidence degraded") || attention.title.contains("degraded"),
        "got title={:?} body={}",
        attention.title,
        attention.body_markdown,
    );
}

/// A live tmux pane whose tool condition has never left `Unknown` raises
/// the degraded-evidence attention and never reaps.
#[tokio::test]
async fn live_tmux_unknown_tool_condition_raises_degraded_evidence_without_reaping() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    live_states.set_activity_for_test(1, WorkerActivity::Working);

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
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
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.tool_condition_unknown, 1);
    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.genuinely_stuck, 0);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());
    let open = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .any(|item| item.kind == STALE_WORKER_ATTENTION_KIND && item.status == "open");
    assert!(open, "unknown tool condition must raise an open stale_worker attention");
}

// An attached, continuously repainting TUI (huge/fresh
// `#{window_activity}`) must NOT rescue a semantically stale worker —
// window_activity is a diagnostic only and is never consulted for the
// health verdict.
#[tokio::test]
async fn fresh_window_activity_does_not_rescue_a_semantically_stale_worker() {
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
    // A spinner that has advanced `window_activity` to the maximum
    // possible reading — as fresh as terminal evidence can look.
    let inspector = StaticTerminalInspector(live_terminal(i64::MAX / 2));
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

    assert_eq!(
        outcome.genuinely_stuck, 1,
        "fresh window_activity must not mask a stale semantic-progress checkpoint",
    );
    assert_eq!(outcome.alive_and_working, 0);
    assert_eq!(outcome.reaped, 0);
    assert!(reaper.reaped().is_empty());
}

/// The tmux-reported dead-pane arm reaps through
/// `reap_observed_worker_death` with the `pane_dead_status` folded into
/// the reason string, and resolves any previously-open `stale_worker`
/// attention for the work item — the ProducerReconciles contract
/// `attention_lifecycle.rs` declares for this kind.
#[tokio::test]
async fn dead_tmux_pane_is_reaped_and_resolves_open_attention() {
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

    // A prior pass raised a stale_worker attention (e.g. the worker was
    // genuinely stuck before its pane died). It must be resolved once
    // the pane is confirmed dead, or it is stranded open forever.
    db.upsert_external_tracker_attention(
        &work_item_id,
        STALE_WORKER_ATTENTION_KIND,
        "Worker appears stuck; inspection required",
        "prior body",
    )
    .unwrap();

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let inspector = StaticTerminalInspector(TerminalLiveness::Dead {
        session_name: "boss-worker-test".to_owned(),
        evidence: DeadPaneEvidence::PaneExited {
            pane_dead_status: Some("143".to_owned()),
        },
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
            cube_client: &AlwaysSucceedsCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.dead, 1);
    assert_eq!(outcome.reaped, 1);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Orphaned
    );
    let run = db.list_runs(&execution_id).unwrap().pop().expect("orphaned run");
    let run_reason = run.result_summary.or(run.error_text).unwrap_or_default();
    assert!(
        run_reason.contains("pane_dead_status=143"),
        "reap reason must record tmux pane_dead_status, got {run_reason:?}"
    );
    // `reap_observed_worker_death` reconciles through the dead-pid-sweep
    // teardown path, not the injected `StaleWorkerReaper` — that
    // reaper backs only the cadence-fallback OS-process kill.
    assert!(reaper.reaped().is_empty());

    let open_items: Vec<_> = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.kind == STALE_WORKER_ATTENTION_KIND && item.status == "open")
        .collect();
    assert!(
        open_items.is_empty(),
        "a dead pane must resolve any open stale_worker attention for the work item: {open_items:?}",
    );
}

/// A tmux probe failure must never be treated as death, and never
/// jumps straight to `genuinely_stuck` — without a confirmed-live
/// session Boss cannot name an exact identity to act on. Once the
/// underlying semantic evidence itself reads non-healthy, it raises the
/// dedicated probe-unavailable attention (recording that cadence
/// result) instead — never destructive, but no longer silent either.
#[tokio::test]
async fn terminal_probe_failure_raises_probe_unavailable_attention_without_reaping() {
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
    let inspector = FailingTerminalInspector;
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

    assert_eq!(outcome.terminal_probe_failed, 1);
    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.dead, 0);
    assert_eq!(
        outcome.genuinely_stuck, 0,
        "no confirmed-live identity ⇒ never genuinely_stuck"
    );
    assert_eq!(outcome.alive_and_working, 0);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(reaper.reaped().is_empty());

    let events = sink.events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].stage, "stale_worker_reconcile");
    assert_eq!(events[0].outcome, "skipped");
    assert_eq!(events[0].details["verdict"], "probe_unavailable");
    assert_eq!(
        events[0].details["semantic_verdict"], "genuinely_stuck",
        "probe-unavailable telemetry must record the underlying cadence result"
    );

    let attention = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .find(|item| item.kind == STALE_WORKER_ATTENTION_KIND)
        .expect("a probe-unavailable attention must be raised");
    assert!(attention.body_markdown.contains("tmux identity probe failed"));
}

/// A slot classified `Healthy` (semantic-progress checkpoint's tool
/// condition is `in_flight`, so it is healthy however stale the
/// threshold) resolves any previously-open `stale_worker` attention —
/// the recovery half of the ProducerReconciles contract. Uses a
/// deliberately ancient `window_activity` reading to prove the
/// terminal signal plays no part in the verdict either way.
#[tokio::test]
async fn alive_and_working_resolves_previously_open_attention() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_tool_in_flight(&live_states, 1);

    db.upsert_external_tracker_attention(
        &work_item_id,
        STALE_WORKER_ATTENTION_KIND,
        "Worker appears stuck; inspection required",
        "prior body",
    )
    .unwrap();

    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution_id, None).await;
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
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
            stale_threshold_secs: ALWAYS_STALE,
            auto_reap_threshold_secs: NEVER_STALE,
        },
    )
    .await;

    assert_eq!(outcome.alive_and_working, 1);
    assert_eq!(outcome.reaped, 0);
    assert!(reaper.reaped().is_empty());

    let open_items: Vec<_> = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.kind == STALE_WORKER_ATTENTION_KIND && item.status == "open")
        .collect();
    assert!(
        open_items.is_empty(),
        "a recovered worker must resolve its open stale_worker attention: {open_items:?}",
    );
}

/// A slot whose execution has already reached a terminal DB status is
/// skipped before the inspector (the production inspector cannot return
/// `Some` for a terminal execution — `tmux_run_for_execution` excludes
/// them) and any open `stale_worker` attention is resolved.
#[tokio::test]
async fn terminal_execution_is_skipped_and_resolves_open_attention() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let work_item_id = create_active_chore(&db, &product_id, "test chore");
    let db = Arc::new(db);
    let execution_id = create_old_execution(&db, &work_item_id);
    db.mark_execution_orphaned(&execution_id, "test: already settled")
        .unwrap();

    let live_states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&live_states, 1, &execution_id, &work_item_id);
    drive_to_working_idle(&live_states, 1);

    db.upsert_external_tracker_attention(
        &work_item_id,
        STALE_WORKER_ATTENTION_KIND,
        "Worker appears stuck; inspection required",
        "prior body",
    )
    .unwrap();

    let coordinator = make_coordinator(db.clone(), 1);
    let reaper = Arc::new(RecordingReaper::new(coordinator.clone()));
    let sink = Arc::new(RecordingDispatchEventSink::new());
    let hold_registry = HoldRegistry::new();
    // No inspector: the production `tmux_run_for_execution` predicate
    // returns `None` for a terminal execution, so this pass skips the
    // inspector and still resolves any open stale_worker attention.
    let outcome = run_one_pass_with_terminal(
        db.as_ref(),
        &live_states,
        None,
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

    assert_eq!(outcome.reaped, 0);
    assert_eq!(outcome.dead, 0);
    assert_eq!(outcome.genuinely_stuck, 0);
    assert_eq!(outcome.alive_and_working, 0);
    assert!(reaper.reaped().is_empty());
    assert!(sink.events().await.is_empty());

    let open_items: Vec<_> = db
        .list_attention_items_for_work_item(&work_item_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.kind == STALE_WORKER_ATTENTION_KIND && item.status == "open")
        .collect();
    assert!(
        open_items.is_empty(),
        "a terminal execution must resolve its open stale_worker attention: {open_items:?}",
    );
}
