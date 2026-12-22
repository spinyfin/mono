//! End-to-end integration tests for the event-driven merge flow using the
//! engine's real [`CoreSweepHost`], [`WorkDb`], [`EventBus`], and
//! [`spawn_merge_flow_subscriber`].
//!
//! Each test verifies that merge-intent outcomes drive conflict resolution,
//! merge retry, and merge-intent state settlement immediately on the event bus
//! without waiting for a periodic merge-poller sweep tick — and that turning
//! off the `merge_flow_event_bus` kill switch restores sweep-only behaviour.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use boss_event_bus::EventBus;
use boss_feature_flags::{FeatureFlagsStore, MERGE_FLOW_EVENT_BUS_FLAG};
use boss_observation_contracts::{OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleState};
use boss_work_db::{GithubMergeIntentInsertInput, PrPollStateInput, WorkerPrCompletionTarget};
use tempfile::tempdir;

use super::*;
use crate::merge_conflict_handoff::{ConflictReport, ConflictSource, report_conflict};
use crate::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess};
use crate::work::CreateExecutionInput;

const REJECTED: &str = "rejected-head";
const RESOLVED: &str = "resolved-head";

#[derive(Default)]
struct RecordingQueue {
    submitted: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectMergeExecutor for RecordingQueue {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        panic!("a resumed merge must pin its repaired head")
    }

    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> Result<DirectMergeSuccess> {
        let head = head.expect("pinned head");
        self.submitted.lock().unwrap().push(head.into());
        Ok(DirectMergeSuccess { head_sha: head.into() })
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct EquivalentRepairReview;

#[async_trait]
impl boss_engine_merge_intent_review::RepairReview for EquivalentRepairReview {
    async fn assess(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        Ok(boss_engine_merge_intent_review::Decision::Equivalent(
            "rebased cleanly without behavioural change".into(),
        ))
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct EventBusMergeFixture {
    db: Arc<WorkDb>,
    pr: String,
    id: String,
    queue: Arc<RecordingQueue>,
    host: Arc<CoreSweepHost>,
    publisher: Arc<RecordingPublisher>,
    probe: Arc<StubProbe>,
    _flag_dir: tempfile::TempDir,
    subscriber: tokio::task::JoinHandle<()>,
}

impl Drop for EventBusMergeFixture {
    fn drop(&mut self) {
        self.subscriber.abort();
    }
}

impl EventBusMergeFixture {
    async fn new(flag_enabled: bool) -> Self {
        static NEXT_PR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(6100);
        let number = NEXT_PR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pr = format!("https://github.com/eventbus/merge/pull/{number}");
        let bus = Arc::new(EventBus::new());
        let db = Arc::new(
            boss_work_db::test_support::open_with_cached_schema(":memory:".into())
                .unwrap()
                .with_event_bus(bus.clone()),
        );
        let (product_id, id) = make_chore_in_review(&db, "Event-driven merge flow", &pr);
        let _ = product_id;
        db.record_merge_intent(&id, &pr, Some(REJECTED)).unwrap();
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&id)
                .pr_url(&pr)
                .head_sha(REJECTED)
                .build(),
            "{}",
        )
        .unwrap();
        // Move initial request timestamps back so dequeue timestamps compare newer.
        let conn = db.connect().unwrap();
        for (table, column) in [("merge_intents", "created_at"), ("github_merge_intents", "created_at")] {
            conn.execute(
                &format!("UPDATE {table} SET {column} = CAST({column} AS INTEGER) - 600"),
                [],
            )
            .unwrap();
        }
        drop(conn);

        let flag_dir = tempdir().unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(flag_dir.path().join("feature-flags.toml")));
        if !flag_enabled {
            flags.set(MERGE_FLOW_EVENT_BUS_FLAG, false).unwrap();
        }
        let queue = Arc::new(RecordingQueue::default());
        let host = Arc::new(
            core_host()
                .with_merge_executor(queue.clone())
                .with_merge_review(Arc::new(EquivalentRepairReview))
                .with_feature_flags(flags.clone()),
        );
        let publisher = Arc::new(RecordingPublisher::default());
        let probe = StubProbe::new();
        let ready = Arc::new(tokio::sync::Notify::new());
        let subscriber = spawn_merge_flow_subscriber(
            MergeFlowSubscriberServices::builder()
                .work_db(db.clone())
                .probe(probe.clone())
                .publisher(publisher.clone())
                .host(host.clone())
                .event_bus(bus.clone())
                .feature_flags(flags.clone())
                .ready(ready.clone())
                .build(),
        );
        tokio::time::timeout(Duration::from_secs(5), ready.notified())
            .await
            .expect("subscriber ready");
        Self::builder()
            .db(db)
            .pr(pr)
            .id(id)
            .queue(queue)
            .host(host)
            .publisher(publisher)
            .probe(probe)
            .flag_dir(flag_dir)
            .subscriber(subscriber)
            .build()
    }

    fn set_probe(&self, mergeability: OpenPrMergeability, head: &str) {
        self.probe.set_with_base_head(
            &self.pr,
            PrLifecycleState::Open(OpenPrStatus {
                mergeability,
                ci: OpenPrCiStatus::Clean,
            }),
            "base-sha",
            head,
        );
    }

    fn resolving_revision(&self) -> Option<String> {
        self.db
            .active_conflict_resolution_for_work_item(&self.id)
            .unwrap()
            .and_then(|attempt| attempt.revision_task_id)
    }

    fn has_deferred_conflict_observation(&self) -> bool {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM task_status_audit
                     WHERE work_item_id = ?1
                       AND property = 'merge_intent'
                       AND reason_code = 'waiting_for_conflict_resolution'
                 )",
                [&self.id],
                |row| row.get(0),
            )
            .unwrap()
    }

    async fn wait_until(&self, what: &str, pred: impl Fn(&Self) -> bool) -> Duration {
        let start = Instant::now();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !pred(self) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        start.elapsed()
    }
}

/// Motivating case (mono#5055): `note_merge_intent_left_queue_at_head` records
/// a `merge_conflict` dequeue and publishes `MergeIntentLeftQueue` after
/// commit. The merge-flow subscriber immediately defers to
/// `waiting_for_conflict_resolution` and starts conflict resolution without any
/// merge-poller sweep tick.
#[tokio::test]
async fn dequeue_for_conflict_starts_resolution_without_a_sweep_tick() {
    let f = EventBusMergeFixture::new(true).await;
    f.set_probe(OpenPrMergeability::Conflict, REJECTED);
    f.db.retire_github_merge_intent(&f.id, &f.pr, "dequeued").unwrap();

    let dequeue_at = boss_engine_utils::epoch_time::now_epoch_secs();
    f.db.note_merge_intent_left_queue_at_head(&f.id, &f.pr, "merge_conflict", dequeue_at, Some(REJECTED))
        .unwrap();

    let latency = f
        .wait_until("conflict resolution started after dequeue", |f| {
            f.resolving_revision().is_some() && f.has_deferred_conflict_observation()
        })
        .await;

    assert!(f.resolving_revision().is_some());
    assert!(f.has_deferred_conflict_observation());
    assert!(
        latency < Duration::from_secs(2),
        "event-driven observe-to-act latency should be sub-second, got {latency:?}",
    );
}

/// A direct-merge attempt failure classified as `conflict` publishes
/// `DirectMergeAttemptFailed` after commit and immediately starts conflict
/// resolution without any sweep tick.
#[tokio::test]
async fn direct_merge_conflict_failure_starts_resolution_without_a_sweep_tick() {
    let f = EventBusMergeFixture::new(true).await;
    f.set_probe(OpenPrMergeability::Conflict, REJECTED);
    f.db.retire_github_merge_intent(&f.id, &f.pr, "merge_conflict").unwrap();
    report_conflict(
        &f.db,
        &ConflictReport {
            source: ConflictSource::MergeRetryRefused,
            work_item_id: &f.id,
            pr_url: &f.pr,
            base_branch: Some("main"),
            head_sha: Some(REJECTED),
        },
    )
    .unwrap();

    f.db.observe_direct_merge_attempt_failed(
        &f.id,
        &f.pr,
        "direct_merge_error",
        "conflict",
        Some("Resolve the PR conflicts before merging again."),
        Some(REJECTED),
    );

    f.wait_until("conflict resolution started after direct-merge conflict", |f| {
        f.resolving_revision().is_some()
    })
    .await;
    assert!(f.resolving_revision().is_some());
}

/// PR mergeability changing to `conflicting` while a merge intent is active
/// publishes `PrMergeabilityConflicting` after commit and immediately starts
/// conflict resolution without any sweep tick.
#[tokio::test]
async fn mergeability_conflicting_with_active_intent_starts_resolution_without_a_sweep_tick() {
    let f = EventBusMergeFixture::new(true).await;
    f.set_probe(OpenPrMergeability::Conflict, REJECTED);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&f.id],
        )
        .unwrap();

    f.db.update_task_pr_poll_state(
        &f.id,
        PrPollStateInput {
            caller: "requested_pr_recheck",
            ci_required_state: "success",
            review_required_state: "approved",
            ci_required_detail: None,
            review_required_detail: None,
            merge_queue_state: None,
            merge_queue_detail: None,
            preserve_merge_queue_state: true,
            pr_mergeable_state: "conflicting",
            pr_merge_state_status: Some("DIRTY"),
            pr_head_sha: Some(REJECTED),
            pr_updated_at: None,
        },
    )
    .unwrap();

    f.wait_until("conflict resolution started after mergeability changed", |f| {
        f.resolving_revision().is_some()
    })
    .await;
    assert!(f.resolving_revision().is_some());
}

/// Once conflict resolution lands and checks are green, `MergeIntentReadyToSettle`
/// immediately retires the conflict, settles the standing merge intent, and
/// re-submits the resolved head without any sweep tick.
#[tokio::test]
async fn conflict_resolution_landing_retries_and_settles_merge_without_a_sweep_tick() {
    let f = EventBusMergeFixture::new(true).await;
    f.set_probe(OpenPrMergeability::Conflict, REJECTED);
    f.db.retire_github_merge_intent(&f.id, &f.pr, "dequeued").unwrap();

    let dequeue_at = boss_engine_utils::epoch_time::now_epoch_secs();
    f.db.note_merge_intent_left_queue_at_head(&f.id, &f.pr, "merge_conflict", dequeue_at, Some(REJECTED))
        .unwrap();
    f.wait_until("conflict resolution revision spawned", |f| {
        f.resolving_revision().is_some()
    })
    .await;

    let first_revision = f.resolving_revision().unwrap();
    let services = MergeFlowSubscriberServices::builder()
        .work_db(f.db.clone())
        .probe(f.probe.clone())
        .publisher(f.publisher.clone())
        .host(f.host.clone())
        .event_bus(Arc::new(EventBus::new()))
        .build();
    let dequeue = boss_event_bus::Event::MergeIntentLeftQueue {
        work_item_id: f.id.clone(),
        pr_url: f.pr.clone(),
        reason: "merge_conflict".into(),
        head_sha: Some(REJECTED.into()),
    };
    for _ in 0..2 {
        boss_engine_merge_poller::handle_merge_flow_event(&services, dequeue.clone()).await;
    }
    run_one_pass(
        &f.db,
        f.probe.as_ref(),
        f.publisher.as_ref(),
        None,
        None,
        Some(f.host.as_ref()),
    )
    .await;
    assert_eq!(f.resolving_revision().as_deref(), Some(first_revision.as_str()));
    let attempts: i64 =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM conflict_resolutions WHERE work_item_id = ?1",
                [&f.id],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(attempts, 1, "replayed dequeue plus sweep must create one attempt");

    // The conflict-resolution worker pushes RESOLVED and completes.
    let revision = f.resolving_revision().expect("active conflict revision");
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    f.db.record_worker_pr_completion(
        &execution.id,
        &f.pr,
        Some(RESOLVED),
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap()
    .expect("publication recorded");
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
            [&revision],
        )
        .unwrap();
    let attempt =
        f.db.active_conflict_resolution_for_work_item(&f.id)
            .unwrap()
            .expect("active conflict attempt");

    // Probe now reports clean + green on the resolved head.
    f.set_probe(OpenPrMergeability::Clean, RESOLVED);
    // Marking the conflict resolution succeeded publishes
    // `MergeIntentReadyToSettle` after commit.
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(RESOLVED))
        .unwrap();

    f.wait_until("resolved head re-submitted without a sweep tick", |f| {
        f.queue.submitted.lock().unwrap().as_slice() == [RESOLVED]
    })
    .await;

    let ready_event = boss_event_bus::Event::MergeIntentReadyToSettle {
        work_item_id: f.id.clone(),
        pr_url: f.pr.clone(),
        head_sha: Some(RESOLVED.into()),
    };
    for _ in 0..2 {
        boss_engine_merge_poller::handle_merge_flow_event(&services, ready_event.clone()).await;
    }
    run_one_pass(
        &f.db,
        f.probe.as_ref(),
        f.publisher.as_ref(),
        None,
        None,
        Some(f.host.as_ref()),
    )
    .await;
    assert_eq!(f.queue.submitted.lock().unwrap().as_slice(), [RESOLVED]);
    assert!(
        f.db.active_merge_intent(&f.id, &f.pr).unwrap().is_some(),
        "the owner's standing merge request stays active across repair and retry",
    );
}

/// With `merge_flow_event_bus` turned OFF, dequeue-for-conflict does nothing
/// until the periodic merge-poller sweep (`run_one_pass`) runs — proving the
/// kill switch restores the previous sweep-only behaviour unchanged.
#[tokio::test]
async fn flag_off_leaves_merge_flow_sweep_driven_as_before() {
    let f = EventBusMergeFixture::new(false).await;
    f.set_probe(OpenPrMergeability::Conflict, REJECTED);
    f.db.retire_github_merge_intent(&f.id, &f.pr, "dequeued").unwrap();

    let dequeue_at = boss_engine_utils::epoch_time::now_epoch_secs();
    f.db.note_merge_intent_left_queue_at_head(&f.id, &f.pr, "merge_conflict", dequeue_at, Some(REJECTED))
        .unwrap();

    // Give the subscriber plenty of time to see and ignore the event.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        f.resolving_revision(),
        None,
        "flag OFF must not start conflict resolution before a sweep tick",
    );
    assert!(
        !f.has_deferred_conflict_observation(),
        "flag OFF must not record waiting_for_conflict_resolution before a sweep tick",
    );

    // Once a periodic sweep tick runs, it drives conflict resolution as before.
    run_one_pass(
        f.db.as_ref(),
        f.probe.as_ref(),
        f.publisher.as_ref(),
        None,
        None,
        Some(f.host.as_ref()),
    )
    .await;
    assert!(
        f.resolving_revision().is_some(),
        "periodic backstop sweep must start conflict resolution when flag is OFF",
    );
    assert!(f.has_deferred_conflict_observation());
}

/// Like-for-like observe-to-act latency measurement comparing the sweep-only
/// baseline (flag OFF, driven by a periodic sweep tick) against the event-bus
/// path (flag ON, zero sweep ticks) on the same host and database fixture.
#[tokio::test]
async fn measure_observe_to_act_latency_before_and_after() {
    // Baseline (flag OFF): simulate a periodic sweep firing after a short
    // representative wait (250 ms stand-in for the production 60 s sweep;
    // real production sweep latency is uniform in [0, 60 s], mean 30 s, and
    // was 39 s in the mono#5055 incident).
    let sweep_wait = Duration::from_millis(250);
    let before_fixture = EventBusMergeFixture::new(false).await;
    before_fixture.set_probe(OpenPrMergeability::Conflict, REJECTED);
    before_fixture
        .db
        .retire_github_merge_intent(&before_fixture.id, &before_fixture.pr, "dequeued")
        .unwrap();
    let before_observed = Instant::now();
    before_fixture
        .db
        .note_merge_intent_left_queue_at_head(
            &before_fixture.id,
            &before_fixture.pr,
            "merge_conflict",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            Some(REJECTED),
        )
        .unwrap();
    tokio::time::sleep(sweep_wait).await;
    assert_eq!(
        before_fixture.resolving_revision(),
        None,
        "before sweep tick fires, flag-OFF baseline has not acted",
    );
    run_one_pass(
        before_fixture.db.as_ref(),
        before_fixture.probe.as_ref(),
        before_fixture.publisher.as_ref(),
        None,
        None,
        Some(before_fixture.host.as_ref()),
    )
    .await;
    assert!(before_fixture.resolving_revision().is_some());
    let before_latency = before_observed.elapsed();

    // Event-bus path (flag ON): zero sweep ticks.
    let after_fixture = EventBusMergeFixture::new(true).await;
    after_fixture.set_probe(OpenPrMergeability::Conflict, REJECTED);
    after_fixture
        .db
        .retire_github_merge_intent(&after_fixture.id, &after_fixture.pr, "dequeued")
        .unwrap();
    let after_observed = Instant::now();
    after_fixture
        .db
        .note_merge_intent_left_queue_at_head(
            &after_fixture.id,
            &after_fixture.pr,
            "merge_conflict",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            Some(REJECTED),
        )
        .unwrap();
    after_fixture
        .wait_until("event-driven conflict resolution started", |f| {
            f.resolving_revision().is_some()
        })
        .await;
    let after_latency = after_observed.elapsed();

    eprintln!(
        "merge_flow_event_bus observe-to-act latency: before_sweep_only_ms={:.2} (with {}ms sweep wait) after_event_bus_ms={:.2}",
        before_latency.as_secs_f64() * 1000.0,
        sweep_wait.as_millis(),
        after_latency.as_secs_f64() * 1000.0,
    );
    assert!(
        after_latency < before_latency,
        "event-bus path ({after_latency:?}) must act faster than sweep-only path ({before_latency:?})",
    );
}
