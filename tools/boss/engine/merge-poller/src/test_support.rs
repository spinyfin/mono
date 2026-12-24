//! Fixtures for tests of the merge poller, shared with the engine's own test
//! suite through the `test-support` feature.

use std::sync::Arc;

use tempfile::TempDir;

use crate::work::WorkDb;

pub use boss_execution_contracts::test_doubles::{NoopCube, RecordingPublisher};
pub use boss_work_db::test_support::{
    TEST_REPO_REMOTE_URL, create_active_chore, create_execution_started_now, create_execution_started_secs_ago,
    create_old_execution, create_product, create_ready_chore_execution, create_spawned_execution, create_test_chore,
    create_test_chore_manual, create_test_product, create_test_product_named, create_test_product_with_repo,
    finish_run_worker_pane_alive, insert_host_capability, log_capture, review_guide_source_packet,
    seed_daily_automation, seed_published_guide, seed_review_guide_series, seed_review_guide_series_for_pr,
    start_tmux_run,
};

/// Build identity stamped on fixture databases. The poller never compares it
/// with a running binary's, only with what the same database recorded.
const FIXTURE_BUILD_IDENTITY: &str = "merge-poller-test-build";

/// Deliver a scripted GitHub timeline event through the production dequeue
/// handler, shared with the engine composition tests.
pub async fn observe_merge_queue_departure(
    db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    candidate: &boss_work_db::PendingMergeCheck,
    event: crate::MergeQueueDequeueEvent,
) {
    crate::merge_queue::clear_github_merge_intent_on_observed_dequeue(
        db,
        publisher,
        candidate,
        &std::collections::HashMap::from([(candidate.pr_url.clone(), vec![event])]),
    )
    .await;
}

/// Drive the production deferred-admission pass with deterministic PR metadata.
pub async fn sweep_deferred_review_admission(
    db: &WorkDb,
    enqueuer: &dyn boss_observation_contracts::ReviewBatchEnqueuer,
) -> crate::SweepOutcome {
    sweep_deferred_review_admission_routed(db, enqueuer, &|_, _| {
        boss_observation_contracts::DeltaRereviewDecision::default()
    })
    .await
}

/// [`sweep_deferred_review_admission`] with the delta re-review routing
/// decision supplied by the caller, as production supplies it from
/// `CompletionRequests::delta_rereview_decision`.
pub async fn sweep_deferred_review_admission_routed(
    db: &WorkDb,
    enqueuer: &dyn boss_observation_contracts::ReviewBatchEnqueuer,
    delta_rereview_decision: &(dyn Fn(&WorkDb, &str) -> boss_observation_contracts::DeltaRereviewDecision + Sync),
) -> crate::SweepOutcome {
    let mut outcome = crate::SweepOutcome::default();
    crate::deferred_review_admission::sweep_deferred_review_admission_with(
        db,
        &RecordingPublisher::default(),
        enqueuer,
        delta_rereview_decision,
        None,
        16,
        &mut outcome,
    )
    .await;
    outcome
}

/// Open a fresh file-backed [`WorkDb`] under a throwaway [`TempDir`], stamped
/// with [`FIXTURE_BUILD_IDENTITY`]. The returned `TempDir` must outlive the
/// `WorkDb`: dropping it deletes the backing `state.db`.
pub fn open_db() -> (TempDir, WorkDb) {
    let (dir, db) = crate::work::test_support::open_db();
    (dir, db.with_engine_build_identity(FIXTURE_BUILD_IDENTITY))
}

/// Like [`open_db`], wrapped in an [`Arc`] for sharing with spawned tasks.
pub fn open_db_arc() -> (TempDir, Arc<WorkDb>) {
    let (dir, db) = open_db();
    (dir, Arc::new(db))
}

/// Turn a card into one whose worker delivered `head` of `pr_url` before its CI
/// finished.
pub fn hold_for_ci(db: &WorkDb, work_item_id: &str, pr_url: &str, head: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', last_status_actor = 'engine' WHERE id = ?1",
            [work_item_id],
        )
        .unwrap();
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(work_item_id.to_owned())
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.record_worker_pr_completion_with_extras(
        &execution.id,
        pr_url,
        boss_work_db::WorkerPrCompletionTarget::InReview,
        boss_work_db::WorkerPrCompletionExtras::builder()
            .pr_head_after(head)
            .ci_acceptance(boss_work_db::CiAcceptance {
                head,
                review_pending: false,
            })
            .build(),
    )
    .unwrap()
    .unwrap();
}
