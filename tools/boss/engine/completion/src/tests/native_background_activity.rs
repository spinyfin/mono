use super::*;
use crate::background_children::BackgroundActivityProbe;
use crate::background_task::{BackgroundTaskLiveness, BackgroundTaskScanCache};
use crate::parked_activity::{FLAG, NativeParkedActivity};
use boss_engine_driver::background_tasks::BackgroundTaskHarness;
use boss_engine_live_worker_state::{LiveWorkerStateRegistry, ParkedActivitySource};
use boss_protocol::{StopReason, WorkerActivity, WorkerEvent};

#[test]
fn native_background_activity_tracks_completion_without_a_model_wakeup() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let source = Arc::new(NativeParkedActivity::new(db, flags.clone(), tasks.clone()));
    let registry = LiveWorkerStateRegistry::new();
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_wait_source(Arc::new(crate::wait_registry::WaitRegistry::new()));
    registry.set_parked_activity_source(source.clone());
    let transcript = workspace.path().join("transcript.jsonl");
    let launch = "{\"type\":\"user\",\"toolUseResult\":{\"backgroundTaskId\":\"check\"}}\n";
    std::fs::write(&transcript, launch).unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now,
        || { BackgroundTaskLiveness::Alive }
    ));
    registry.apply_event(
        1,
        &WorkerEvent::Stop {
            session_id: "s".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        },
    );
    assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
    assert!(source.evidence(&run, now).unwrap().background_running);
    // A missed exit notification, failed sweep, or stale cached observation
    // cannot hold the completion probe indefinitely.
    assert!(!source.evidence(&run, now + 60).unwrap().background_running);
    let completion = serde_json::json!({"type":"queue-operation","operation":"enqueue","content":"<task-notification><task-id>check</task-id><status>completed</status></task-notification>"});
    std::fs::write(&transcript, format!("{launch}{completion}\n")).unwrap();
    assert!(!tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now + 1,
        || { BackgroundTaskLiveness::Alive }
    ));
    registry.reconcile_declared_waits(now + 1);
    assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Idle);
    assert_eq!(registry.has_native_background_work(&run, now + 1), Some(false));
    flags.set(FLAG, false).unwrap();
    assert!(source.evidence(&run, now + 1).is_none());
}

#[test]
fn native_background_activity_keeps_a_real_open_question_visible() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    let question = boss_protocol::OperatorQuestion {
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        text: "Use the replacement service?".into(),
        explanation: "The current service is unavailable.".into(),
    };
    crate::work::insert_question(&db.connect().unwrap(), &run, "proposal", &question).unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let source = Arc::new(NativeParkedActivity::new(db, flags, tasks.clone()));
    let transcript = workspace.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"toolUseResult\":{\"backgroundTaskId\":\"check\"}}\n",
    )
    .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now,
        || { BackgroundTaskLiveness::Alive }
    ));
    let registry = LiveWorkerStateRegistry::new();
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_parked_activity_source(source.clone());
    registry.apply_event(
        1,
        &WorkerEvent::Stop {
            session_id: "s".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        },
    );
    assert!(source.evidence(&run, now).unwrap().open_question);
    assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    assert_eq!(
        registry.has_native_background_work(&run, now),
        None,
        "an open question is not evidence that native background work is absent"
    );
}

#[test]
fn native_background_activity_open_question_without_observation_is_indeterminate() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    let question = boss_protocol::OperatorQuestion {
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        text: "Use the replacement service?".into(),
        explanation: "The current service is unavailable.".into(),
    };
    crate::work::insert_question(&db.connect().unwrap(), &run, "proposal", &question).unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let source = Arc::new(NativeParkedActivity::new(db, flags, tasks));
    let registry = Arc::new(LiveWorkerStateRegistry::new());
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_parked_activity_source(source.clone());
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(source.evidence(&run, now).unwrap().open_question);
    assert_eq!(registry.has_native_background_work(&run, now), None);
    let probe = crate::background_children::RegistryBackgroundActivityProbe::new(registry);
    assert!(
        probe.live_delegated_descendant_count(&run).is_err(),
        "open question with no scan must keep recovery indeterminate"
    );
}

#[tokio::test]
async fn native_background_exit_releases_the_existing_recurring_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let registry = Arc::new(LiveWorkerStateRegistry::new());
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_parked_activity_source(Arc::new(NativeParkedActivity::new(db.clone(), flags, tasks.clone())));
    let TestHarness { handler, probes, .. } = TestHarness::new(db, StubPrDetector::ok(None));
    let handler = handler.with_background_activity_probe(Arc::new(
        crate::background_children::RegistryBackgroundActivityProbe::new(registry),
    ));
    let transcript = workspace.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"toolUseResult\":{\"backgroundTaskId\":\"check\"}}\n",
    )
    .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now,
        || { BackgroundTaskLiveness::Alive }
    ));
    assert!(matches!(
        handler.on_stop(&run).await,
        StopOutcome::BackgroundChildrenPending { .. }
    ));
    assert!(probes.snapshot().is_empty());
    assert!(handler.pending_background_nudge_execution_ids().contains(&run));
    std::fs::write(&transcript, "{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"<task-notification><task-id>check</task-id><status>completed</status></task-notification>\"}\n").unwrap();
    assert!(!tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now,
        || { BackgroundTaskLiveness::Alive }
    ));
    assert_eq!(
        handler.recheck_background_nudge(&run).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert!(
        !probes.snapshot().is_empty(),
        "no wake-up: the existing nudge must resume the worker"
    );
}
