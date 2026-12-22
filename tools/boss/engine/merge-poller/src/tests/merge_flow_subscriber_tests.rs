//! Unit tests for the supervised merge-flow event subscriber.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_event_bus::{Event, EventBus};
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
use boss_feature_flags::{FeatureFlagsStore, MERGE_FLOW_EVENT_BUS_FLAG, MERGE_FLOW_REVIEW_WAKEUP_FLAG};
use boss_observation_contracts::{
    DesignDetection, OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState,
};
use boss_work_db::{PendingMergeCheck, PrPollStateInput, PrStateChecker, WorkDb};
use tempfile::tempdir;
use tokio::sync::Notify;

use super::*;
use crate::host::{ConflictCleared, ConflictHandling, ConflictResponse, LoopPasses, PopulationRequests, SweepPasses};

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct RecordingMergeHost {
    conflicts_detected: AtomicUsize,
    hang_first_conflict: AtomicBool,
    conflict_started: Notify,
    waiting_resumed: AtomicUsize,
    after_conflict_resumed: AtomicUsize,
    notify: Notify,
}

impl RecordingMergeHost {
    async fn wait_for(&self, f: impl Fn(&Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if f(self) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("merge flow subscriber did not invoke host before timeout");
    }
}

#[async_trait]
impl ConflictHandling for RecordingMergeHost {
    async fn on_conflict_detected(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _response: ConflictResponse<'_>,
        _pr_checker: &dyn PrStateChecker,
        _candidate: &PendingMergeCheck,
        _probe: &PrLifecycleProbe,
    ) -> bool {
        if self.hang_first_conflict.swap(false, Ordering::SeqCst) {
            self.conflict_started.notify_one();
            std::future::pending::<()>().await;
        }
        self.conflicts_detected.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        true
    }

    async fn on_conflict_resolved(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _cube_client: Option<&dyn CubeClient>,
        _candidate: &PendingMergeCheck,
        _cleared: ConflictCleared<'_>,
    ) -> bool {
        false
    }

    async fn resume_waiting_merge(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _candidate: &PendingMergeCheck,
        _probe: &PrLifecycleProbe,
    ) -> bool {
        self.waiting_resumed.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        false
    }

    async fn resume_merge_after_conflict(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _candidate: &PendingMergeCheck,
    ) {
        self.after_conflict_resumed.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn retire_moot_conflict_revisions(&self, _: &WorkDb, _: &PendingMergeCheck, _: &[String]) -> usize {
        0
    }
}

#[async_trait]
impl DesignDetection for RecordingMergeHost {
    async fn on_task_doc_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str) {}
    async fn on_task_doc_pr_merged(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: Option<&str>) {}
    async fn on_design_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str) {}
    async fn on_design_pr_merged(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str, _: Option<&str>) {}
}

impl PopulationRequests for RecordingMergeHost {
    fn enqueue_from_merge(&self, _: &WorkDb, _: PopulationRequest) {}
}

impl crate::host::SweepHost for RecordingMergeHost {}

impl LoopPasses for RecordingMergeHost {
    fn start_passes(&self) -> Box<dyn SweepPasses> {
        Box::new(NoopSweepPasses)
    }
}

/// A probe that panics once on its first call and delegates to `inner`
/// afterwards, to verify `spawn_supervised` restarts the subscriber and
/// reconciles the active merge intent on recovery.
struct PanicOnceProbe {
    panicked: AtomicBool,
    ci_factory: crate::SharedCiLogReaderFactory,
    inner: Arc<StubProbe>,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl MergeProbe for PanicOnceProbe {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        assert_eq!(
            boss_gh_telemetry::current_caller(),
            crate::callers::MERGE_POLLER_REQUESTED
        );
        let factory = crate::try_task_ci_log_reader_factory().expect("subscriber CI override");
        assert!(Arc::ptr_eq(&factory, &self.ci_factory));
        let diff = crate::fetch_pr_diff_summary(pr_url, Instant::now() + Duration::from_secs(1)).await;
        assert_eq!(diff.status, "subscriber override");
        self.calls.lock().unwrap().push(pr_url.to_owned());
        if !self.panicked.swap(true, Ordering::SeqCst) {
            panic!("simulated merge-flow subscriber panic");
        }
        self.inner.probe(pr_url).await
    }
}

fn seed_in_review_with_intent(pr_url: &str) -> (Arc<WorkDb>, Arc<EventBus>, String) {
    let bus = Arc::new(EventBus::new());
    let db = Arc::new(
        boss_work_db::test_support::open_with_cached_schema(":memory:".into())
            .unwrap()
            .with_event_bus(bus.clone()),
    );
    let (_, id) = make_chore_in_review(&db, "Event-driven merge", pr_url);
    db.record_merge_intent(&id, pr_url, Some("head-1")).unwrap();
    (db, bus, id)
}

#[tokio::test]
async fn subscriber_reacts_to_each_merge_outcome_event_without_a_sweep_tick() {
    let pr = "https://github.com/example/merge-flow/pull/9101";
    let (db, bus, id) = seed_in_review_with_intent(pr);
    let probe = StubProbe::new();
    let host = Arc::new(RecordingMergeHost::default());
    let publisher = Arc::new(RecordingPublisher::default());
    let dir = tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));

    let ready = Arc::new(Notify::new());
    let handle = spawn_merge_flow_subscriber(
        MergeFlowSubscriberServices::builder()
            .work_db(db.clone())
            .probe(probe.clone())
            .publisher(publisher.clone())
            .host(host.clone())
            .event_bus(bus.clone())
            .ready(ready.clone())
            .feature_flags(flags)
            .build(),
    );

    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("subscriber ready");

    // 1. Dequeue for conflict drives conflict detection immediately.
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-1",
        "head-1",
    );
    let now = boss_engine_utils::epoch_time::now_epoch_secs() + 10;
    db.note_merge_intent_left_queue_at_head(&id, pr, "merge_conflict", now, Some("head-1"))
        .unwrap();
    host.wait_for(|h| h.conflicts_detected.load(Ordering::SeqCst) >= 1)
        .await;
    assert_eq!(host.conflicts_detected.load(Ordering::SeqCst), 1);

    // 2. Direct-merge failure with conflict classification drives conflict detection.
    db.observe_direct_merge_attempt_failed(&id, pr, "direct_merge_error", "conflict", Some("dirty"), Some("head-1"));
    host.wait_for(|h| h.conflicts_detected.load(Ordering::SeqCst) >= 2)
        .await;
    assert_eq!(host.conflicts_detected.load(Ordering::SeqCst), 2);

    // 3. PR mergeability transitioning to conflicting while merge intent is active.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_mergeable_state = 'mergeable' WHERE id = ?1", [&id])
        .unwrap();
    db.update_task_pr_poll_state(
        &id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: true,
            pr_mergeable_state: "conflicting",
            pr_merge_state_status: Some("DIRTY"),
            pr_head_sha: Some("head-1"),
            pr_updated_at: None,
        },
    )
    .unwrap();
    host.wait_for(|h| h.conflicts_detected.load(Ordering::SeqCst) >= 3)
        .await;
    assert_eq!(host.conflicts_detected.load(Ordering::SeqCst), 3);

    // 4. Clean+green readiness drives merge retry + merge-intent settle.
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-2",
        "head-2",
    );
    db.update_task_pr_poll_state(
        &id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: true,
            pr_mergeable_state: "mergeable",
            pr_merge_state_status: Some("CLEAN"),
            pr_head_sha: Some("head-2"),
            pr_updated_at: None,
        },
    )
    .unwrap();
    host.wait_for(|h| h.after_conflict_resumed.load(Ordering::SeqCst) >= 1)
        .await;
    assert_eq!(host.after_conflict_resumed.load(Ordering::SeqCst), 1);

    handle.abort();
}

#[tokio::test]
async fn kill_switch_off_restores_sweep_only_behaviour_and_toggles_live() {
    let pr = "https://github.com/example/merge-flow/pull/9102";
    let (db, bus, id) = seed_in_review_with_intent(pr);
    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-1",
        "head-1",
    );
    let host = Arc::new(RecordingMergeHost::default());
    let publisher = Arc::new(RecordingPublisher::default());
    let dir = tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));
    flags.set(MERGE_FLOW_EVENT_BUS_FLAG, false).unwrap();

    let ready = Arc::new(Notify::new());
    let handle = spawn_merge_flow_subscriber(
        MergeFlowSubscriberServices::builder()
            .work_db(db.clone())
            .probe(probe.clone())
            .publisher(publisher.clone())
            .host(host.clone())
            .event_bus(bus.clone())
            .ready(ready.clone())
            .feature_flags(flags.clone())
            .build(),
    );

    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("subscriber ready");
    let now = boss_engine_utils::epoch_time::now_epoch_secs() + 10;
    db.note_merge_intent_left_queue_at_head(&id, pr, "merge_conflict", now, Some("head-1"))
        .unwrap();
    db.observe_direct_merge_attempt_failed(&id, pr, "direct_merge_error", "conflict", Some("dirty"), Some("head-1"));
    bus.publish(Event::PrMergeabilityConflicting {
        work_item_id: id.clone(),
        pr_url: pr.into(),
        head_sha: Some("head-1".into()),
    });

    // Give the background task plenty of turns to receive and ignore events.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        host.conflicts_detected.load(Ordering::SeqCst),
        0,
        "flag OFF must leave conflict detection to the periodic sweep",
    );
    assert_eq!(
        probe.call_count(pr),
        0,
        "flag OFF must not probe GitHub from the event subscriber",
    );

    // Toggling the flag back ON at runtime restores event-driven reaction with
    // no restart.
    flags.set(MERGE_FLOW_EVENT_BUS_FLAG, true).unwrap();
    bus.publish(Event::PrMergeabilityConflicting {
        work_item_id: id.clone(),
        pr_url: pr.into(),
        head_sha: Some("head-1".into()),
    });
    host.wait_for(|h| h.conflicts_detected.load(Ordering::SeqCst) >= 1)
        .await;
    assert_eq!(host.conflicts_detected.load(Ordering::SeqCst), 1);

    handle.abort();
}

#[tokio::test]
async fn supervised_subscriber_restarts_after_panic_and_reconciles_owed_conflict() {
    let pr = "https://github.com/example/merge-flow/pull/9103";
    let (db, bus, id) = seed_in_review_with_intent(pr);
    let inner = StubProbe::new();
    inner.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-1",
        "head-1",
    );
    let ci_factory: crate::SharedCiLogReaderFactory = Arc::new(|_, _| panic!("unused CI reader"));
    let diff_fetcher: crate::PrDiffSummaryFetcher = Arc::new(|_| {
        Box::pin(async {
            boss_protocol::CiPrDiffSummary::builder()
                .additions(0)
                .deletions(0)
                .changed_files_count(0)
                .status("subscriber override")
                .build()
        })
    });
    let probe = Arc::new(PanicOnceProbe {
        panicked: AtomicBool::new(false),
        ci_factory: ci_factory.clone(),
        inner,
        calls: Mutex::new(Vec::new()),
    });
    let host = Arc::new(RecordingMergeHost::default());
    let publisher = Arc::new(RecordingPublisher::default());

    let ready = Arc::new(Notify::new());
    let handle = spawn_merge_flow_subscriber(
        MergeFlowSubscriberServices::builder()
            .work_db(db.clone())
            .probe(probe.clone())
            .publisher(publisher.clone())
            .host(host.clone())
            .event_bus(bus.clone())
            .ci_log_reader_factory(ci_factory)
            .pr_diff_fetcher(diff_fetcher)
            .ready(ready.clone())
            .build(),
    );

    // Triggering a dequeue causes attempt #1 to panic inside `probe.probe`.
    // `spawn_supervised` restarts the subscriber, whose startup recovery scan
    // picks up the still-owed conflict fix and invokes `on_conflict_detected`.
    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("subscriber ready");
    let now = boss_engine_utils::epoch_time::now_epoch_secs() + 10;
    db.note_merge_intent_left_queue_at_head(&id, pr, "merge_conflict", now, Some("head-1"))
        .unwrap();

    host.wait_for(|h| h.conflicts_detected.load(Ordering::SeqCst) >= 1)
        .await;
    assert_eq!(host.conflicts_detected.load(Ordering::SeqCst), 1);
    assert!(
        probe.calls.lock().unwrap().len() >= 2,
        "expected initial panicking probe plus recovery probe on restart",
    );

    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn subscriber_timeout_releases_apply_lock_and_processes_next_event() {
    let pr = "https://github.com/example/merge-flow/pull/9104";
    let (db, bus, id) = seed_in_review_with_intent(pr);
    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-1",
        "head-1",
    );
    let host = Arc::new(RecordingMergeHost {
        hang_first_conflict: AtomicBool::new(true),
        ..Default::default()
    });
    let ready = Arc::new(Notify::new());
    let handle = spawn_merge_flow_subscriber(
        MergeFlowSubscriberServices::builder()
            .work_db(db.clone())
            .probe(probe.clone())
            .publisher(Arc::new(RecordingPublisher::default()))
            .host(host.clone())
            .event_bus(bus.clone())
            .ready(ready.clone())
            .build(),
    );
    ready.notified().await;
    let event = Event::PrMergeabilityConflicting {
        work_item_id: id,
        pr_url: pr.into(),
        head_sha: Some("head-1".into()),
    };
    bus.publish(event.clone());
    host.conflict_started.notified().await;
    bus.publish(event);
    tokio::time::advance(crate::RECONCILE_ONE_TIMEOUT).await;
    host.wait_for(|h| h.conflicts_detected.load(Ordering::SeqCst) == 1)
        .await;
    // The next event needs the same apply lock; reaching the host proves both
    // cancellation released it and the sequential subscriber kept processing.
    handle.abort();
}

#[tokio::test]
async fn review_wakeup_flag_gates_wait_satisfied_without_affecting_other_merge_events() {
    let pr = "https://github.com/example/merge-flow/pull/9105";
    let (db, bus, id) = seed_in_review_with_intent(pr);
    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-1",
        "head-1",
    );
    let host = Arc::new(RecordingMergeHost::default());
    let dir = tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));
    assert!(
        flags.is_enabled(MERGE_FLOW_REVIEW_WAKEUP_FLAG),
        "merge_flow_review_wakeup must default ON"
    );

    let ready = Arc::new(Notify::new());
    let handle = spawn_merge_flow_subscriber(
        MergeFlowSubscriberServices::builder()
            .work_db(db.clone())
            .probe(probe.clone())
            .publisher(Arc::new(RecordingPublisher::default()))
            .host(host.clone())
            .event_bus(bus.clone())
            .feature_flags(flags.clone())
            .ready(ready.clone())
            .build(),
    );
    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("subscriber ready");

    // With flag ON (default), MergeIntentWaitSatisfied immediately wakes settlement.
    bus.publish(Event::MergeIntentWaitSatisfied {
        work_item_id: id.clone(),
        pr_url: pr.into(),
        reason: "review_verdict_applied".into(),
        head_sha: Some("head-1".into()),
    });
    host.wait_for(|h| h.after_conflict_resumed.load(Ordering::SeqCst) >= 1)
        .await;
    assert_eq!(host.after_conflict_resumed.load(Ordering::SeqCst), 1);

    // Turning merge_flow_review_wakeup OFF suppresses MergeIntentWaitSatisfied...
    flags.set(MERGE_FLOW_REVIEW_WAKEUP_FLAG, false).unwrap();
    bus.publish(Event::MergeIntentWaitSatisfied {
        work_item_id: id.clone(),
        pr_url: pr.into(),
        reason: "review_skipped".into(),
        head_sha: Some("head-1".into()),
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        host.after_conflict_resumed.load(Ordering::SeqCst),
        1,
        "flag OFF must ignore MergeIntentWaitSatisfied"
    );

    // ...while existing MergeIntentReadyToSettle events still work normally.
    bus.publish(Event::MergeIntentReadyToSettle {
        work_item_id: id,
        pr_url: pr.into(),
        head_sha: Some("head-1".into()),
    });
    host.wait_for(|h| h.after_conflict_resumed.load(Ordering::SeqCst) >= 2)
        .await;
    assert_eq!(host.after_conflict_resumed.load(Ordering::SeqCst), 2);

    handle.abort();
}
