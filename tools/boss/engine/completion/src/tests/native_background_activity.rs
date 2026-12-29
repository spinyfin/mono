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
    registry.set_wait_source(Arc::new(crate::wait_registry::WaitRegistry::new()));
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

#[test]
fn native_background_activity_keeps_unresolved_worker_signal_waiting_for_input() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    db.create_attention_item(CreateAttentionItemInput {
        work_item_id: None,
        kind: crate::worker_escalation::WORKER_BLOCKED_ATTENTION_KIND.into(),
        title: "Worker blocked on missing credentials".into(),
        body_markdown: "Missing token".into(),
        execution_id: Some(run.clone()),
        status: None,
        resolved_at: None,
    })
    .unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let source = Arc::new(NativeParkedActivity::new(db.clone(), flags, tasks));
    let registry = LiveWorkerStateRegistry::new();
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_wait_source(Arc::new(crate::wait_registry::WaitRegistry::new()));
    registry.set_parked_activity_source(source.clone());
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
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
        "an unresolved blocker must keep native background activity indeterminate"
    );

    db.resolve_attention_kind_for_execution(&run, crate::worker_escalation::WORKER_BLOCKED_ATTENTION_KIND)
        .unwrap();
    registry.reconcile_declared_waits(now + 1);
    assert!(!source.evidence(&run, now + 1).unwrap().open_question);
    assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Idle);
}

#[test]
fn untracked_claude_async_launch_clears_prior_negative_and_stays_indeterminate() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let registry = Arc::new(LiveWorkerStateRegistry::new());
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_parked_activity_source(Arc::new(NativeParkedActivity::new(db, flags, tasks.clone())));
    let probe = crate::background_children::RegistryBackgroundActivityProbe::new(registry);
    let transcript = workspace.path().join("transcript.jsonl");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    std::fs::write(
        &transcript,
        "{\"type\":\"assistant\",\"message\":{\"content\":\"ok\"}}\n",
    )
    .unwrap();
    assert!(!tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now,
        || { BackgroundTaskLiveness::Alive }
    ));
    assert_eq!(probe.live_delegated_descendant_count(&run), Ok(0));

    std::fs::write(
        &transcript,
        concat!(
            "{\"type\":\"assistant\",\"message\":{\"content\":\"ok\"}}\n",
            "{\"type\":\"user\",\"toolUseResult\":{\"isAsync\":true,\"status\":\"async_launched\"}}\n",
        ),
    )
    .unwrap();
    assert!(!tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now + 1,
        || { BackgroundTaskLiveness::Alive }
    ));
    assert!(
        probe.live_delegated_descendant_count(&run).is_err(),
        "untrackable async launch must stay indeterminate rather than reusing a prior negative"
    );
}

#[test]
fn completion_authority_respects_registry_background_probe_verdicts() {
    use crate::recovery::{
        CompletionAuthority, RecoveryLivenessProbe, RecoveryReason, RecoverySource, RecoveryWorkerLiveness,
    };

    struct FixedLiveness(RecoveryWorkerLiveness);
    impl RecoveryLivenessProbe for FixedLiveness {
        fn recovery_liveness(&self, _execution_id: &str) -> RecoveryWorkerLiveness {
            self.0
        }
    }

    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = fixture(workspace.path());
    let exec = db.get_execution(&run).unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    let tasks = Arc::new(BackgroundTaskScanCache::new());
    let registry = Arc::new(LiveWorkerStateRegistry::new());
    registry.register_spawn(1, &run, "opus", 42, None);
    registry.set_parked_activity_source(Arc::new(NativeParkedActivity::new(
        db.clone(),
        flags.clone(),
        tasks.clone(),
    )));
    let probe = Arc::new(crate::background_children::RegistryBackgroundActivityProbe::new(
        registry,
    ));
    let transcript = workspace.path().join("transcript.jsonl");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    let make_handler = |liveness: RecoveryWorkerLiveness| {
        TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_feature_flags(flags.clone())
            .with_background_activity_probe(probe.clone())
            .with_recovery_liveness(Arc::new(FixedLiveness(liveness)))
    };

    // 1. No observation stays deferred (indeterminate probe).
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Dead).completion_authority(
            &exec,
            RecoverySource::UndeclaredBackstop,
            Some(&|| true),
        ),
        Err(RecoveryReason::LiveDescendants)
    );

    // 2. Live native task yields LiveDescendants even for a dead worker or eligible backstop.
    let launch = "{\"type\":\"user\",\"toolUseResult\":{\"backgroundTaskId\":\"check\"}}\n";
    std::fs::write(&transcript, launch).unwrap();
    assert!(tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now,
        || { BackgroundTaskLiveness::Alive }
    ));
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Dead).completion_authority(&exec, RecoverySource::ColdLookup, None,),
        Err(RecoveryReason::LiveDescendants)
    );
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Dead).completion_authority(
            &exec,
            RecoverySource::UndeclaredBackstop,
            Some(&|| true),
        ),
        Err(RecoveryReason::LiveDescendants)
    );

    // 3. Fresh negative scan grants recovery only for eligible stable-idle backstop or confirmed dead worker.
    let completion = "{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"<task-notification><task-id>check</task-id><status>completed</status></task-notification>\"}\n";
    std::fs::write(&transcript, format!("{launch}{completion}")).unwrap();
    assert!(!tasks.poll_with_probe(
        &run,
        BackgroundTaskHarness::Claude,
        &transcript,
        Some(workspace.path()),
        now + 1,
        || { BackgroundTaskLiveness::Alive }
    ));
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Alive).completion_authority(&exec, RecoverySource::ColdLookup, None,),
        Err(RecoveryReason::WorkerActive)
    );
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Unknown).completion_authority(&exec, RecoverySource::ColdLookup, None,),
        Err(RecoveryReason::WorkerLivenessUnknown)
    );
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Alive).completion_authority(
            &exec,
            RecoverySource::UndeclaredBackstop,
            Some(&|| false),
        ),
        Err(RecoveryReason::WorkerActive)
    );
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Alive).completion_authority(
            &exec,
            RecoverySource::UndeclaredBackstop,
            Some(&|| true),
        ),
        Ok(CompletionAuthority::Recovery {
            source: RecoverySource::UndeclaredBackstop,
            reason: RecoveryReason::UnansweredDeclaration,
        })
    );
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Dead).completion_authority(&exec, RecoverySource::ColdLookup, None,),
        Ok(CompletionAuthority::Recovery {
            source: RecoverySource::ColdLookup,
            reason: RecoveryReason::WorkerGone,
        })
    );

    // 4. Open operator question keeps recovery deferred even with a fresh negative scan.
    let question = boss_protocol::OperatorQuestion {
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        text: "Proceed?".into(),
        explanation: "Need confirmation.".into(),
    };
    crate::work::insert_question(&db.connect().unwrap(), &run, "proposal", &question).unwrap();
    assert_eq!(
        make_handler(RecoveryWorkerLiveness::Dead).completion_authority(
            &exec,
            RecoverySource::UndeclaredBackstop,
            Some(&|| true),
        ),
        Err(RecoveryReason::LiveDescendants)
    );
}
