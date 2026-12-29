//! Exercise the real classification -> terminal recheck -> destructive path.
use super::*;
use std::time::Duration;

use boss_host_suspension::{FakeHostClock, HostClock, LOCAL_HOST_ID};

struct SleepsOnRecheck {
    clock: FakeHostClock,
    calls: StdMutex<usize>,
    sleep_on_recheck: bool,
}

#[async_trait]
impl WorkerTerminalInspector for SleepsOnRecheck {
    async fn inspect(&self, _: &str) -> Result<Option<TerminalLiveness>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 && self.sleep_on_recheck {
            // No periodic sample: the destructive path must read the clock.
            self.clock.advance_asleep(Duration::from_secs(3600));
        }
        Ok(Some(live_terminal(0)))
    }
}

async fn sweep(
    awake: u64,
    asleep: u64,
    sleep_on_recheck: bool,
    enabled: bool,
    terminal: bool,
) -> StaleWorkerSweepOutcome {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let item = create_active_chore(&db, &product, "idle worker");
    let db = Arc::new(db);
    let execution = create_old_execution(&db, &item);
    let states = LiveWorkerStateRegistry::new();
    register_slot(&states, 1, &execution, &item);
    let since = boss_engine_utils::epoch_time::now_epoch_secs() - 7200;
    db.force_started_at_for_test(&execution, since - 60).unwrap();
    states.seed_semantic_progress(
        1,
        &SemanticProgressCheckpoint {
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: crate::semantic_progress::SemanticTurnCondition::Unknown,
            progress_at: iso8601_utc(since),
        },
    );
    states.set_activity_for_test(1, WorkerActivity::Working);
    states.set_last_event_at_for_test(1, iso8601_utc(since));
    assert_eq!(
        states.semantic_progress_for_slot(1).unwrap().progress_at,
        iso8601_utc(since)
    );
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot", since * 1000);
    db.begin_engine_host_session(
        crate::work::OpenEngineHostSession::builder()
            .sample(clock.sample().unwrap())
            .build(),
    )
    .unwrap();
    clock.advance_awake(Duration::from_secs(awake));
    clock.advance_asleep(Duration::from_secs(asleep));
    let inspector = SleepsOnRecheck {
        clock: clock.clone(),
        calls: StdMutex::new(0),
        sleep_on_recheck,
    };
    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution, None).await;
    let reaper = RecordingReaper::new(coordinator.clone());
    let sink = RecordingDispatchEventSink::new();
    let hold = HoldRegistry::new();
    let cube = RecordingCube::default();
    let result = run_one_pass_with_policy(
        &db,
        &states,
        terminal.then_some(&inspector as &dyn WorkerTerminalInspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold,
            cube_client: &cube,
        },
        StaleWorkerSweepPolicy {
            idle_clock: enabled.then_some(&clock as &dyn HostClock),
            timing: StaleWorkerSweepTiming {
                thresholds: StaleWorkerThresholds {
                    stale_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
                    auto_reap_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
                },
                startup_grace_secs: STALE_GRACE_SECS,
            },
            preserve_undeclared: true,
        },
    )
    .await;
    assert_eq!(reaper.reaped().is_empty(), result.reaped == 0);
    assert_eq!(
        db.get_execution(&execution).unwrap().status == ExecutionStatus::Orphaned,
        result.reaped > 0
    );
    result
}

#[tokio::test]
async fn hour_with_three_awake_minutes_is_not_stopped() {
    let result = sweep(180, 3420, false, true, true).await;
    assert_eq!(result.reaped, 0);
    assert_eq!(result.genuinely_stuck, 0);
}

#[tokio::test]
async fn thirty_one_awake_minutes_stops_hung_worker() {
    assert_eq!(sweep(1860, 0, false, true, true).await.reaped, 1);
}

#[tokio::test]
async fn sleep_between_classification_and_recheck_aborts_stop() {
    let result = sweep(1860, 0, true, true, true).await;
    assert_eq!(result.reaped, 0);
    assert_eq!(result.auto_reap_aborted, 1);
}

#[tokio::test]
async fn first_sweep_after_waking_does_not_stop_already_stale_worker() {
    let result = sweep(1860, 3600, false, true, true).await;
    assert_eq!(result.reaped, 0);
    assert_eq!(result.genuinely_stuck, 0);
}

#[tokio::test]
async fn wake_grace_does_not_resolve_open_stale_worker_attention() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let item = create_active_chore(&db, &product, "idle worker");
    let db = Arc::new(db);
    let execution = create_old_execution(&db, &item);
    let states = LiveWorkerStateRegistry::new();
    register_slot(&states, 1, &execution, &item);
    let since = boss_engine_utils::epoch_time::now_epoch_secs() - 7200;
    db.force_started_at_for_test(&execution, since - 60).unwrap();
    states.seed_semantic_progress(
        1,
        &SemanticProgressCheckpoint {
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: crate::semantic_progress::SemanticTurnCondition::Unknown,
            progress_at: iso8601_utc(since),
        },
    );
    states.set_activity_for_test(1, WorkerActivity::Working);
    states.set_last_event_at_for_test(1, iso8601_utc(since));
    db.upsert_external_tracker_attention(
        &item,
        STALE_WORKER_ATTENTION_KIND,
        "Worker appears stuck; inspection required",
        "prior body",
    )
    .unwrap();
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot", since * 1000);
    db.begin_engine_host_session(
        crate::work::OpenEngineHostSession::builder()
            .sample(clock.sample().unwrap())
            .build(),
    )
    .unwrap();
    clock.advance_awake(Duration::from_secs(1860));
    clock.advance_asleep(Duration::from_secs(3600));
    let inspector = SleepsOnRecheck {
        clock: clock.clone(),
        calls: StdMutex::new(0),
        sleep_on_recheck: false,
    };
    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution, None).await;
    let reaper = RecordingReaper::new(coordinator.clone());
    let sink = RecordingDispatchEventSink::new();
    let hold = HoldRegistry::new();
    let outcome = run_one_pass_with_policy(
        &db,
        &states,
        Some(&inspector as &dyn WorkerTerminalInspector),
        coordinator,
        &sink,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &hold,
            cube_client: &RecordingCube::default(),
        },
        StaleWorkerSweepPolicy {
            idle_clock: Some(&clock as &dyn HostClock),
            timing: StaleWorkerSweepTiming {
                thresholds: StaleWorkerThresholds {
                    stale_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
                    auto_reap_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
                },
                startup_grace_secs: STALE_GRACE_SECS,
            },
            preserve_undeclared: true,
        },
    )
    .await;
    assert_eq!(outcome.alive_and_working, 0);
    assert_eq!(outcome.reaped, 0);
    let open_items: Vec<_> = db
        .list_attention_items_for_work_item(&item)
        .unwrap()
        .into_iter()
        .filter(|attention| attention.kind == STALE_WORKER_ATTENTION_KIND && attention.status == "open")
        .collect();
    assert!(
        !open_items.is_empty(),
        "wake grace must not resolve an open stale_worker attention: {open_items:?}"
    );
}

#[tokio::test]
async fn emergency_switch_restores_wall_clock_behavior() {
    assert_eq!(sweep(180, 3420, false, false, true).await.reaped, 1);
}

#[tokio::test]
async fn cadence_fallback_also_excludes_sleep_and_eventually_stops() {
    assert_eq!(sweep(180, 3420, false, true, false).await.reaped, 0);
    assert_eq!(sweep(1860, 0, false, true, false).await.reaped, 1);
}

#[tokio::test]
async fn shared_sampler_advances_wake_anchor_even_without_periodic_ticks() {
    let (_dir, db) = open_db();
    let db = Arc::new(db);
    let since = 1_800_000_000_000;
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot", since);
    let monitor = crate::host_timing::spawn_with_store(
        Box::new(clock.clone()),
        crate::host_timing::HostTimingConfig {
            interval: Duration::from_secs(3600),
            ..Default::default()
        },
        db.clone(),
        Arc::new(boss_event_bus::EventBus::new()),
    );
    let reader = monitor.idle_clock();
    clock.advance_awake(Duration::from_secs(1860));
    clock.advance_asleep(Duration::from_secs(3600));
    let first = db.observed_host_idle_since(since, reader.as_ref()).unwrap();
    assert!(first.wake_grace);
    clock.advance_awake(Duration::from_secs(crate::work::STALE_WORKER_WAKE_GRACE_SECS as u64));
    let next = db.observed_host_idle_since(since, reader.as_ref()).unwrap();
    assert!(!next.wake_grace);
    assert_eq!(next.awake_idle_secs, 1920);
    monitor.abort();
}
