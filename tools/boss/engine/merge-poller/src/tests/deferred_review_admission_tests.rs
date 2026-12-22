//! `sweep_deferred_review_admission` against `in_review` cycle roots whose
//! newest pre-merge batch left the current head unreviewed.

use super::*;
use crate::work::{ReviewBatchCreateInput, ReviewBatchDispatch};
use boss_observation_contracts::ReviewBatchEnqueuer;
use boss_protocol::ExecutionKind;

const PR_URL: &str = "https://github.com/example/repo/pull/42";

/// Stub for the `gh pr view` metadata fetch: admits a batch at a fixed head.
struct FixedHeadEnqueuer {
    head: &'static str,
}

#[async_trait]
impl ReviewBatchEnqueuer for FixedHeadEnqueuer {
    async fn enqueue(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
    ) -> Result<ReviewBatchDispatch> {
        self.enqueue_with_mode(
            work_db,
            work_item_id,
            repo_remote_url,
            pr_url,
            review_pool_size,
            boss_observation_contracts::DeltaRereviewDecision::default(),
        )
        .await
    }

    async fn enqueue_with_mode(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
        decision: boss_observation_contracts::DeltaRereviewDecision,
    ) -> Result<ReviewBatchDispatch> {
        // As the production enqueuer builds it: keyed on the cycle root, and
        // naming the candidate when that is a revision of the root.
        let root_id = work_db.review_cycle_root_id(work_item_id);
        let mut input = batch_input(root_id.clone(), pr_url, self.head);
        input.legacy_task_id = (work_item_id != root_id).then(|| work_item_id.to_owned());
        input.single_reviewer_light = decision.single_reviewer_light;
        work_db.create_pre_merge_review_batch_for_pool(input, repo_remote_url, review_pool_size)
    }
}

fn batch_input(root_id: String, pr_url: &str, head: &str) -> ReviewBatchCreateInput {
    ReviewBatchCreateInput::builder()
        .cycle_root_id(root_id)
        .base_sha("base-sha")
        .classification(
            boss_protocol::ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                .profile(boss_protocol::ReviewProfile::Light)
                .subsystem_buckets(vec!["src".to_owned()])
                .build(),
        )
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url(pr_url)
        .target_sha(head)
        .build()
}

fn in_review_root(db: &WorkDb) -> String {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "review target");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![root.id, PR_URL],
        )
        .unwrap();
    root.id
}

/// Create a batch at `head` and settle all its leaf executions as terminal.
fn settled_batch(
    db: &WorkDb,
    root_id: &str,
    head: &str,
) -> (boss_protocol::ReviewBatch, Vec<crate::work::WorkExecution>) {
    match db
        .create_pre_merge_review_batch(
            batch_input(root_id.to_owned(), PR_URL, head),
            "https://github.com/example/repo",
        )
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => {
            for execution in &executions {
                db.mark_execution_redundant(&execution.id).unwrap();
            }
            (batch, executions)
        }
        other => panic!("expected a new batch, got {other:?}"),
    }
}

fn batches_for(db: &WorkDb, root_id: &str) -> Vec<(i64, String, String)> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT generation, target_sha, status FROM pr_review_batches
             WHERE cycle_root_id = ?1 ORDER BY created_at, generation, id",
        )
        .unwrap();
    stmt.query_map([root_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[tokio::test]
async fn standing_merge_request_without_review_history_does_not_create_review_obligation() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root = in_review_root(&db);
    db.record_merge_intent(&root, PR_URL, Some("original")).unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'replacement' WHERE id = ?1", [&root])
        .unwrap();
    let publisher = RecordingPublisher::default();
    assert_eq!(
        sweep(&db, &publisher, "replacement").await.review_admission_recovered,
        0
    );
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
    assert!(db.review_batches_for_cycle_root(&root).unwrap().is_empty());
}

#[tokio::test]
async fn standing_merge_request_admits_a_head_published_after_a_successful_review() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root = in_review_root(&db);
    let (batch, executions) = settled_batch(&db, &root, "original");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
        [&batch.id],
    )
    .unwrap();
    conn.execute("INSERT INTO pr_review_verdicts
        (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, created_at, batch_id)
        VALUES ('original-verdict', ?1, ?2, 'original', 0, 0, ?3, '1', ?4)",
        rusqlite::params![executions[0].id, root, crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, batch.id]).unwrap();
    conn.execute("UPDATE tasks SET pr_head_sha = 'replacement' WHERE id = ?1", [&root])
        .unwrap();
    drop(conn);
    let publisher = RecordingPublisher::default();
    assert_eq!(
        sweep(&db, &publisher, "replacement").await.review_admission_recovered,
        0
    );

    db.record_merge_intent(&root, PR_URL, Some("original")).unwrap();
    // The merge flow can publish a head without a completing revision worker.
    // A guide is a separate execution and cannot satisfy pre-merge review.
    let guide = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(boss_protocol::ExecutionKind::PrReviewGuide)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    assert_eq!(
        db.get_execution(&guide.id).unwrap().status,
        boss_protocol::ExecutionStatus::Completed
    );
    let outcome = sweep(&db, &publisher, "replacement").await;
    assert_eq!(outcome.review_admission_recovered, 1);
    let replacement = db
        .review_batches_for_cycle_root(&root)
        .unwrap()
        .into_iter()
        .find(|b| b.target_sha == "replacement")
        .expect("new head has a real pre-merge batch");
    assert!(
        db.review_batch_members(&replacement.id)
            .unwrap()
            .iter()
            .any(|member| member.execution_id.is_some())
    );
    assert!(db.active_merge_intent(&root, PR_URL).unwrap().is_some());
    assert_eq!(
        sweep(&db, &publisher, "replacement").await.review_admission_recovered,
        0
    );
}

async fn sweep(db: &WorkDb, publisher: &RecordingPublisher, head: &'static str) -> SweepOutcome {
    let mut outcome = SweepOutcome::default();
    super::super::deferred_review_admission::sweep_deferred_review_admission_with(
        db,
        publisher,
        &FixedHeadEnqueuer { head },
        &|_, _| boss_observation_contracts::DeltaRereviewDecision::default(),
        None,
        16,
        &mut outcome,
    )
    .await;
    outcome
}

/// Test double for [`CompletionRequests`] that drives the production
/// `pass.rs` and `sweep.rs` deferred-admission wiring (`handler.delta_rereview_decision`)
/// with permanent repeat-round routing and deterministic PR metadata (`FixedHeadEnqueuer`).
struct DeltaRoutingCompletionHandler {
    enqueuer: FixedHeadEnqueuer,
    asked: std::sync::Mutex<Vec<String>>,
}

impl DeltaRoutingCompletionHandler {
    fn new(head: &'static str) -> Self {
        Self {
            enqueuer: FixedHeadEnqueuer { head },
            asked: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl CompletionRequests for DeltaRoutingCompletionHandler {
    fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
        Vec::new()
    }
    async fn recheck_background_nudge(&self, _execution_id: &str) -> Option<StopOutcome> {
        None
    }
    fn review_pool_size(&self) -> usize {
        16
    }
    async fn force_release(&self, _execution_id: &str) {}
    async fn record_parent_pr_merge_cancellation(
        &self,
        _: &crate::work::WorkExecution,
        _: boss_protocol::ExecutionStatus,
        _: &str,
    ) {
    }
    async fn force_stop_execution(&self, _execution_id: &str) {}
    async fn recheck_for_pr(&self, _execution_id: &str) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    async fn recheck_for_pr_late(&self, _candidate: &crate::work::LatePrCandidate) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    fn reconcile_review_guide_source_from_probe(&self, _: &str, _: &str, _: &str, _: &str, _: i64) {}
    fn speculative_conflict_prediction_enabled(&self) -> bool {
        false
    }
    fn stacked_pr_auto_structuring_enabled(&self) -> bool {
        false
    }
    fn mechanical_rebase_enabled(&self) -> bool {
        false
    }
    fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
        &self.enqueuer
    }
    fn delta_rereview_decision(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
    ) -> boss_observation_contracts::DeltaRereviewDecision {
        self.asked.lock().unwrap().push(work_item_id.to_owned());
        let root_id = work_db.review_cycle_root_id(work_item_id);
        let (review_cycle, last_reviewed_sha) = work_db.get_task_review_cycle_state(&root_id).unwrap_or((0, None));
        let is_repeat = review_cycle >= 1 && last_reviewed_sha.as_deref().is_some_and(|s| !s.is_empty());
        boss_observation_contracts::DeltaRereviewDecision {
            single_reviewer_light: is_repeat,
        }
    }
}

fn seed_reaped_candidate(db: &WorkDb, review_cycle: i64, last_reviewed_sha: Option<&str>) -> (String, String) {
    let root_id = in_review_root(db);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET review_cycle = ?2, last_reviewed_sha = ?3 WHERE id = ?1",
            rusqlite::params![root_id, review_cycle, last_reviewed_sha],
        )
        .unwrap();
    let (reaped, _) = settled_batch(db, &root_id, "head-a");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'failed' WHERE batch_id = ?1",
            rusqlite::params![reaped.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'failed' WHERE id = ?1",
            rusqlite::params![reaped.id],
        )
        .unwrap();
    }
    (root_id, reaped.id)
}

/// Drive deferred admission through the production `run_one_pass_tracked`
/// entry (`pass.rs`) with a `CompletionRequests` double: round 1 admits a full
/// two-leaf batch, and repeat rounds admit a solo Light-tier batch, leaving
/// `delta_rereview_arm` unset.
#[tokio::test]
async fn run_one_pass_routes_deferred_admission_through_completion_handler() {
    for (label, review_cycle, last_sha, expected_solo, expected_members) in [
        ("round1", 0, None, false, 2),
        ("round2_no_sha", 1, None, false, 2),
        ("round2_repeat", 1, Some("head-0"), true, 1),
    ] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let (root_id, reaped_id) = seed_reaped_candidate(&db, review_cycle, last_sha);
        let probe = StubProbe::new();
        probe.set(PR_URL, PrLifecycleState::Open(OpenPrStatus::clean()));
        let handler = DeltaRoutingCompletionHandler::new("head-a");
        let state = PassState::default();

        let (outcome, _) = run_one_pass_tracked(
            &db,
            probe.as_ref(),
            &RecordingPublisher::default(),
            SweepHandlers {
                cube_client: None,
                completion_handler: Some(&handler),
                host: None,
                parked_ids: None,
            },
            &state,
            Duration::from_secs(30),
        )
        .await;

        assert_eq!(outcome.review_admission_recovered, 1, "{label}");
        assert_eq!(handler.asked(), vec![root_id.clone()], "{label}");
        let batch = db
            .review_batches_for_cycle_root(&root_id)
            .unwrap()
            .into_iter()
            .find(|b| b.id != reaped_id)
            .expect("batch admitted");
        assert_eq!(batch.single_reviewer, expected_solo, "{label}");
        assert_eq!(batch.delta_rereview_arm, None, "{label}");
        assert_eq!(
            db.review_batch_members(&batch.id).unwrap().len(),
            expected_members,
            "{label}"
        );
    }
}

/// Drive deferred admission through the production `reconcile_batch` entry
/// (`sweep.rs`) with a `CompletionRequests` double, asserting the targeted
/// sweep calls `handler.delta_rereview_decision` and admits the matching shape.
#[tokio::test]
async fn reconcile_batch_routes_deferred_admission_through_completion_handler() {
    for (label, review_cycle, last_sha, expected_solo, expected_members) in [
        ("round1", 0, None, false, 2),
        ("round2_repeat", 1, Some("head-0"), true, 1),
    ] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let (root_id, reaped_id) = seed_reaped_candidate(&db, review_cycle, last_sha);
        let probe = StubProbe::new();
        probe.set(PR_URL, PrLifecycleState::Open(OpenPrStatus::clean()));
        let handler = DeltaRoutingCompletionHandler::new("head-a");
        let urls = vec![PR_URL.to_owned()];

        let (outcome, _) = reconcile_batch(
            &db,
            probe.as_ref(),
            &RecordingPublisher::default(),
            None,
            Some(&handler),
            None,
            &urls,
        )
        .await;

        assert_eq!(outcome.review_admission_recovered, 1, "{label}");
        assert_eq!(handler.asked(), vec![root_id.clone()], "{label}");
        let batch = db
            .review_batches_for_cycle_root(&root_id)
            .unwrap()
            .into_iter()
            .find(|b| b.id != reaped_id)
            .expect("batch admitted");
        assert_eq!(batch.single_reviewer, expected_solo, "{label}");
        assert_eq!(batch.delta_rereview_arm, None, "{label}");
        assert_eq!(
            db.review_batch_members(&batch.id).unwrap().len(),
            expected_members,
            "{label}"
        );
    }
}

/// An `in_review` root whose newest batch was reaped gets generation 2 at
/// the same head, and the recovery is counted and published.
#[tokio::test]
async fn sweep_remints_a_reaped_batch_for_an_in_review_root() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root_id = in_review_root(&db);
    let (batch, _) = settled_batch(&db, &root_id, "head-a");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'failed' WHERE batch_id = ?1",
            rusqlite::params![batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'failed' WHERE id = ?1",
            rusqlite::params![batch.id],
        )
        .unwrap();
    }
    let publisher = RecordingPublisher::default();

    let outcome = sweep(&db, &publisher, "head-a").await;

    assert_eq!(outcome.review_admission_recovered, 1);
    assert_eq!(
        batches_for(&db, &root_id),
        vec![
            (1, "head-a".to_owned(), "failed".to_owned()),
            (2, "head-a".to_owned(), "collecting".to_owned()),
        ]
    );
    assert!(
        publisher
            .lifecycle_reasons()
            .await
            .contains(&"review_admission_recovered".to_owned())
    );
}

/// An `in_review` root whose newest batch completed as `stale_head` gets a
/// generation-1 batch at the head the PR has now.
#[tokio::test]
async fn sweep_admits_the_new_head_after_a_stale_head_verdict() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root_id = in_review_root(&db);
    let (batch, executions) = settled_batch(&db, &root_id, "head-a");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            rusqlite::params![batch.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_verdicts (
                id, execution_id, work_item_id, head_sha, findings_count,
                revision_warranted, gate_outcome, revision_task_id, created_at, batch_id, proposal_id
             ) VALUES ('rvv_stale', ?1, ?2, 'head-a', 2, 1, ?3, NULL, '1', ?4, 'prop_stale')",
            rusqlite::params![
                executions[0].id,
                root_id,
                crate::work::REVIEW_GATE_OUTCOME_STALE_HEAD,
                batch.id
            ],
        )
        .unwrap();
    }
    let publisher = RecordingPublisher::default();

    let outcome = sweep(&db, &publisher, "head-b").await;

    assert_eq!(outcome.review_admission_recovered, 1);
    assert_eq!(
        batches_for(&db, &root_id),
        vec![
            (1, "head-a".to_owned(), "completed".to_owned()),
            (1, "head-b".to_owned(), "collecting".to_owned()),
        ]
    );

    // The replacement batch switches the arm off: a second pass is a no-op.
    let again = sweep(&db, &publisher, "head-b").await;
    assert_eq!(again.review_admission_recovered, 0);
}

/// Enqueuer that fails the test if the sweep reaches it.
struct PanicEnqueuer;

#[async_trait]
impl ReviewBatchEnqueuer for PanicEnqueuer {
    async fn enqueue(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: usize) -> Result<ReviewBatchDispatch> {
        panic!("a held candidate must not be enqueued (it would fetch PR metadata for nothing)");
    }
}

/// A candidate outside the dispatch focus set is counted as still deferred
/// and never reaches the enqueuer, so a held root costs no PR fetch.
#[tokio::test]
async fn sweep_skips_enqueue_for_roots_held_by_focus() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root_id = in_review_root(&db);
    db.file_admission_deferred_attention(&root_id, PR_URL).unwrap();
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.insert(
        boss_protocol::DispatchFocusTargetKind::Project,
        "proj_elsewhere".to_owned(),
    );
    db.save_dispatch_focus(&focus).unwrap();
    let publisher = RecordingPublisher::default();
    let mut outcome = SweepOutcome::default();

    super::super::deferred_review_admission::sweep_deferred_review_admission_with(
        &db,
        &publisher,
        &PanicEnqueuer,
        &|_, _| boss_observation_contracts::DeltaRereviewDecision::default(),
        None,
        16,
        &mut outcome,
    )
    .await;

    assert_eq!(outcome.review_admission_recovered, 0);
    assert_eq!(outcome.review_admission_still_deferred, 1);
}

/// Focus restricts new spawns, not the transition for a settled head.
#[tokio::test]
async fn focus_held_settled_review_advances_and_resolves_deferred_attention() {
    for keep_batch in [true, false] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let root_id = in_review_root(&db);
        let (batch, executions) = settled_batch(&db, &root_id, "head-a");
        // A completed batch owns one aggregate verdict, attached to its
        // latest reviewer execution for the pending-review advance query.
        let execution = executions.iter().max_by_key(|e| (&e.created_at, &e.id)).unwrap();
        {
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO pr_review_verdicts
                (id, execution_id, work_item_id, head_sha, findings_count,
                 revision_warranted, gate_outcome, created_at, batch_id)
             VALUES (?1, ?1, ?2, 'head-a', 0, 0, ?3, '1', ?4)",
                    rusqlite::params![
                        execution.id,
                        root_id,
                        crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                        batch.id
                    ],
                )
                .unwrap();
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
                [&batch.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root_id])
            .unwrap();
        db.file_admission_deferred_attention(&root_id, PR_URL).unwrap();
        let mut focus = boss_protocol::DispatchFocus::default();
        focus.insert(
            boss_protocol::DispatchFocusTargetKind::Project,
            "proj_elsewhere".to_owned(),
        );
        db.save_dispatch_focus(&focus).unwrap();

        if !keep_batch {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE pr_review_verdicts SET batch_id = NULL WHERE batch_id = ?1",
                [&batch.id],
            )
            .unwrap();
            conn.execute("DELETE FROM pr_review_batches WHERE id = ?1", [&batch.id])
                .unwrap();
        }

        let outcome = sweep(&db, &RecordingPublisher::default(), "head-a").await;

        assert_eq!(outcome.reviewer_fallback_advanced, 1);
        assert_eq!(outcome.review_admission_still_deferred, 0);
        assert!(
            matches!(db.get_work_item(&root_id).unwrap(), boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) if t.status == boss_protocol::TaskStatus::InReview)
        );
        assert!(
            db.list_open_attention_items_of_kind(crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
                .unwrap()
                .is_empty()
        );
    }
}

// ── a revision held on a root that is outside dispatch focus ───────────────

/// A revision of `root_id` whose implementation run finished without
/// stamping a contributed head (it ended by declaring delivery), held
/// `active` with the root's PR stamped on it and an open deferred marker.
fn held_revision(db: &WorkDb, root_id: &str, launched: bool) -> String {
    let revision_id = "task_held_revision";
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at,
                                parent_task_id, pr_url, explicitly_launched)
             SELECT ?1, product_id, 'revision', 'Fix review findings', '', 'active', '1', '1', ?2, ?3, ?4
             FROM tasks WHERE id = ?2",
            rusqlite::params![revision_id, root_id, PR_URL, launched],
        )
        .unwrap();
    let implementation = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(revision_id)
                .kind(ExecutionKind::RevisionImplementation)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = '2' WHERE id = ?1",
            [&implementation.id],
        )
        .unwrap();
    db.file_admission_deferred_attention(revision_id, PR_URL).unwrap();
    revision_id.to_owned()
}

fn focus_elsewhere(db: &WorkDb) -> boss_protocol::DispatchFocus {
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.insert(
        boss_protocol::DispatchFocusTargetKind::Project,
        "proj_elsewhere".to_owned(),
    );
    db.save_dispatch_focus(&focus).unwrap();
    focus
}

fn task_status(db: &WorkDb, task_id: &str) -> boss_protocol::TaskStatus {
    match db.get_work_item(task_id).unwrap() {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task.status,
        other => panic!("expected a task, got {other:?}"),
    }
}

fn open_deferred_markers(db: &WorkDb) -> Vec<String> {
    db.list_open_attention_items_of_kind(crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
        .unwrap()
        .into_iter()
        .filter_map(|item| item.work_item_id)
        .collect()
}

/// The root that owns the PR is outside focus and was never launched. A
/// revision that was explicitly launched has its push reviewed anyway; one
/// that was not stays deferred, without a PR fetch.
#[tokio::test]
async fn sweep_admits_the_review_of_a_launched_revisions_push_through_focus() {
    for launched in [true, false] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let root_id = in_review_root(&db);
        let revision_id = held_revision(&db, &root_id, launched);
        let focus = focus_elsewhere(&db);
        let publisher = RecordingPublisher::default();
        let mut outcome = SweepOutcome::default();

        if launched {
            outcome = sweep(&db, &publisher, "head-a").await;
        } else {
            super::super::deferred_review_admission::sweep_deferred_review_admission_with(
                &db,
                &publisher,
                &PanicEnqueuer,
                &|_, _| boss_observation_contracts::DeltaRereviewDecision::default(),
                None,
                16,
                &mut outcome,
            )
            .await;
        }

        let batches = db.review_batches_for_cycle_root(&root_id).unwrap();
        if !launched {
            assert_eq!(outcome.review_admission_still_deferred, 1);
            assert!(batches.is_empty());
            assert_eq!(open_deferred_markers(&db), vec![revision_id]);
            continue;
        }
        assert_eq!(outcome.review_admission_recovered, 1, "{outcome:?}");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].producing_work_item_id.as_deref(), Some(revision_id.as_str()));
        let members = db.list_executions(Some(&root_id)).unwrap();
        assert_eq!(members.len(), 2);
        assert!(
            db.executions_outside_dispatch_focus(&members, &focus)
                .unwrap()
                .is_empty(),
            "the admitted reviewers must be able to dispatch"
        );
        assert!(open_deferred_markers(&db).is_empty());
        assert_eq!(
            task_status(&db, &revision_id),
            boss_protocol::TaskStatus::Active,
            "the revision stays held while its review runs"
        );
    }
}

/// The revision's review was deferred, then run by a batch admitted against
/// the root (`bossctl review start`). That batch is settled at the head the
/// PR still has, so the revision leaves its hold and its marker is cleared.
#[tokio::test]
async fn sweep_releases_a_revision_whose_head_was_reviewed_under_its_root() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root_id = in_review_root(&db);
    let revision_id = held_revision(&db, &root_id, false);
    let (batch, executions) = settled_batch(&db, &root_id, "head-a");
    // The batch's one verdict is recorded against the root, on its newest
    // reviewer execution.
    let reviewer = executions.iter().max_by_key(|e| (&e.created_at, &e.id)).unwrap();
    {
        let conn = db.connect().unwrap();
        // An explicit start records its launch on the root it is admitted for.
        conn.execute("UPDATE tasks SET explicitly_launched = 1 WHERE id = ?1", [&root_id])
            .unwrap();
        conn.execute(
            "INSERT INTO pr_review_verdicts
                (id, execution_id, work_item_id, head_sha, findings_count,
                 revision_warranted, gate_outcome, created_at, batch_id)
             VALUES (?1, ?1, ?2, 'head-a', 0, 0, ?3, '1', ?4)",
            rusqlite::params![
                reviewer.id,
                root_id,
                crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                batch.id
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            [&batch.id],
        )
        .unwrap();
    }
    focus_elsewhere(&db);
    // The marker a deferral left behind, as rows deferred before admission
    // cleared it for the whole cycle still carry.
    db.file_admission_deferred_attention(&revision_id, PR_URL).unwrap();

    let outcome = sweep(&db, &RecordingPublisher::default(), "head-a").await;

    assert_eq!(outcome.reviewer_fallback_advanced, 1, "{outcome:?}");
    assert_eq!(task_status(&db, &revision_id), boss_protocol::TaskStatus::InReview);
    assert!(open_deferred_markers(&db).is_empty());
    assert_eq!(
        db.review_batches_for_cycle_root(&root_id).unwrap().len(),
        1,
        "a settled head is not reviewed again"
    );
}

/// The batch for the head the revision pushed failed for good: both
/// automatic generations ended without a verdict, so no replacement will be
/// minted and no verdict row exists. A failed batch is a terminal decision,
/// so the revision leaves its hold on the sweep's next pass without a verdict.
#[tokio::test]
async fn sweep_releases_a_revision_whose_heads_batch_failed_without_a_verdict() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root_id = in_review_root(&db);
    let revision_id = held_revision(&db, &root_id, false);
    let (batch, _) = settled_batch(&db, &root_id, "head-a");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'failed' WHERE batch_id = ?1",
            rusqlite::params![batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'failed', generation = ?2 WHERE id = ?1",
            rusqlite::params![batch.id, crate::work::MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS],
        )
        .unwrap();
    }
    let publisher = RecordingPublisher::default();

    let outcome = sweep(&db, &publisher, "head-a").await;

    assert_eq!(outcome.reviewer_fallback_advanced, 1, "{outcome:?}");
    assert_eq!(task_status(&db, &revision_id), boss_protocol::TaskStatus::InReview);
    assert!(open_deferred_markers(&db).is_empty());
    assert_eq!(
        batches_for(&db, &root_id),
        vec![(
            crate::work::MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS,
            "head-a".to_owned(),
            "failed".to_owned()
        )],
        "the generation cap is not exceeded to release the revision"
    );

    // Nothing is left for a later pass to find.
    let again = sweep(&db, &publisher, "head-a").await;
    assert_eq!(again.reviewer_fallback_advanced, 0, "{again:?}");
}

#[tokio::test(start_paused = true)]
async fn review_pool_sampling_survives_yield_before_upkeep() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root = in_review_root(&db);
    db.create_pre_merge_review_batch(batch_input(root, PR_URL, "head"), "https://github.com/example/repo")
        .unwrap();
    let expected = db.review_pool_reserved_units().unwrap();
    assert!(expected.0 + expected.1 > 0);
    let state = PassState::default();
    let (outcome, _) = run_one_pass_tracked(
        &db,
        StubProbe::new().as_ref(),
        &RecordingPublisher::default(),
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome.reserved_review_units, expected.0 + expected.1);
    assert!(
        !state
            .trace()
            .timings()
            .phases
            .iter()
            .any(|p| p.phase == PassPhase::ReviewBatchUpkeep)
    );
}

fn contributed_head(db: &WorkDb, revision_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT revision_stop_contributed_head FROM work_executions
             WHERE work_item_id = ?1 AND kind = 'revision_implementation' AND status = 'completed'",
            [revision_id],
            |row| row.get(0),
        )
        .unwrap()
}

/// A revision's run ended by declaring delivery while the review pool was
/// full. The sweep's first pass is deferred again and records the head the
/// revision is held for. Its next pass, with room in the pool, creates the
/// batch for that revision, so the batch's verdict can find it.
#[tokio::test]
async fn sweep_records_the_head_of_a_revision_deferred_for_a_full_pool() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root_id = in_review_root(&db);
    let revision_id = held_revision(&db, &root_id, false);
    assert_eq!(contributed_head(&db, &revision_id), None);
    let publisher = RecordingPublisher::default();
    // Another PR's review takes the pool's only slot.
    let other_root = in_review_root(&db);
    let ReviewBatchDispatch::Created { batch: occupier, .. } = db
        .create_pre_merge_review_batch_for_pool(
            batch_input(other_root, PR_URL, "other-head"),
            "https://github.com/example/repo",
            crate::work::PRE_MERGE_BATCH_RESERVATION_UNITS as usize,
        )
        .unwrap()
    else {
        panic!("an empty pool must admit the occupying review");
    };

    let mut outcome = SweepOutcome::default();
    super::super::deferred_review_admission::sweep_deferred_review_admission_with(
        &db,
        &publisher,
        &FixedHeadEnqueuer { head: "head-a" },
        &|_, _| boss_observation_contracts::DeltaRereviewDecision::default(),
        None,
        crate::work::PRE_MERGE_BATCH_RESERVATION_UNITS as usize,
        &mut outcome,
    )
    .await;

    assert_eq!(outcome.review_admission_still_deferred, 1, "{outcome:?}");
    assert!(db.review_batches_for_cycle_root(&root_id).unwrap().is_empty());
    assert_eq!(contributed_head(&db, &revision_id).as_deref(), Some("head-a"));
    assert_eq!(open_deferred_markers(&db), vec![revision_id.clone()]);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            [&occupier.id],
        )
        .unwrap();
    let outcome = sweep(&db, &publisher, "head-a").await;

    assert_eq!(outcome.review_admission_recovered, 1, "{outcome:?}");
    let batches = db.review_batches_for_cycle_root(&root_id).unwrap();
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    assert_eq!(batch.producing_work_item_id.as_deref(), Some(revision_id.as_str()));
    assert_eq!(batch.target_sha, "head-a");
    assert!(open_deferred_markers(&db).is_empty());

    // Drive the sweep-created batch all the way to a clean verdict and verify
    // it releases the held revision with no unplaceable attention item left open.
    let members = db.review_batch_members(&batch.id).unwrap();
    let leaf_execs: Vec<String> = members
        .into_iter()
        .filter(|m| m.role != boss_protocol::ReviewBatchMemberRole::Supervisor)
        .filter_map(|m| m.execution_id)
        .collect();
    assert_eq!(leaf_execs.len(), 2, "sweep batch must dispatch both leaf reviewers");
    for reviewer_exec_id in &leaf_execs {
        db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: reviewer_exec_id,
            work_item_id: &root_id,
            kind: boss_protocol::ProposalKind::ReviewReport,
            payload_json: &format!(
                r#"{{"batch_id":"{}","target_sha":"head-a","report":{{"batch_id":"{}","pr_url":"{PR_URL}","target_sha":"head-a","phase":"pre_merge","summary":"Clean.","coverage":{{"files_inspected":[],"files_omitted":[],"limitations":[]}},"findings":[]}}}}"#,
                batch.id, batch.id
            ),
            idempotency_key: "report",
        })
        .unwrap()
        .unwrap();
    }
    let supervisor_exec_id = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == boss_protocol::ReviewBatchMemberRole::Supervisor)
        .and_then(|m| m.execution_id)
        .expect("both leaf reports must dispatch the supervisor");
    let verdict_payload = serde_json::json!({
        "batch_id": batch.id,
        "verdict": {
            "batch_id": batch.id,
            "pr_url": PR_URL,
            "target_sha": "head-a",
            "phase": "pre_merge",
            "summary": "Clean review.",
            "revision_warranted": false,
            "findings": [],
            "contradictions": [],
        },
    })
    .to_string();
    let verdict = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &supervisor_exec_id,
            work_item_id: &root_id,
            kind: boss_protocol::ProposalKind::ReviewVerdict,
            payload_json: &verdict_payload,
            idempotency_key: "verdict",
        })
        .unwrap()
        .unwrap();
    let inputs = db.review_verdict_comparison(&verdict.proposal.id).unwrap();
    db.apply_observed_review_verdict_proposal(
        &verdict.proposal.id,
        &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open).with_head_sha("head-a"),
        crate::work::ReviewVerdictObservation {
            head_observation_generation: db.pr_head_observation_generation(&inputs.cycle_root_id).unwrap(),
            inputs,
            freshness: Some(crate::work::PreMergeTargetFreshness::Current),
            deletions: Some(Vec::new()),
            severity_gate_bar: Default::default(),
            post_merge_pr_metadata_followup_completion: true,
        },
    )
    .unwrap();

    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        boss_protocol::ReviewBatchStatus::Completed
    );
    let rev_status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM tasks WHERE id = ?1", [&revision_id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rev_status, "in_review");
    assert!(
        db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND
        )
        .unwrap()
        .is_empty()
    );
}

/// Regression for mono#4781: an active merge request waits on review while
/// `review_cycle` has reached the cap, the current head `1e665f9d` already
/// recorded `skipped_cycle_cap`, and the earlier review batch on `977f5471`
/// finishes later as `stale_head`. Once that stale-head verdict lands,
/// deferred review admission must mint a pre-merge review batch for `1e665f9d`.
#[tokio::test]
async fn standing_merge_request_recovers_current_head_after_cycle_cap_skip_and_stale_head_verdict() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let root = in_review_root(&db);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET pr_head_sha = '1e665f9d', last_reviewed_sha = 'prior-clean', review_cycle = 3
             WHERE id = ?1",
            [&root],
        )
        .unwrap();

    // An older-head review batch on 977f5471 is still running when the merge is requested.
    db.record_merge_intent(&root, PR_URL, Some("977f5471")).unwrap();
    let (older_batch, older_execs) = settled_batch(&db, &root, "977f5471");

    // The current head 1e665f9d is skipped with `skipped_cycle_cap`.
    let writer = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.record_settled_review_skip(
        &writer.id,
        &root,
        Some("1e665f9d"),
        crate::work::REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
        Some("prior-clean"),
        None,
    )
    .unwrap();

    let publisher = RecordingPublisher::default();
    // While the older batch on 977f5471 is still non-terminal (`collecting`), admission waits for it.
    assert_eq!(sweep(&db, &publisher, "1e665f9d").await.review_admission_recovered, 0);

    // The older batch on 977f5471 finishes after the head moved and is recorded as `stale_head`.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
            [&older_batch.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_verdicts
             (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, created_at, batch_id)
             VALUES ('stale-977f5471', ?1, ?2, '977f5471', 0, 0, ?3, '2', ?4)",
            rusqlite::params![
                older_execs[0].id,
                root,
                crate::work::REVIEW_GATE_OUTCOME_STALE_HEAD,
                older_batch.id,
            ],
        )
        .unwrap();

    // Without the feature flag, `skipped_cycle_cap` suppresses readmission even after `stale_head`.
    db.set_merge_request_current_head_review(false).unwrap();
    assert_eq!(sweep(&db, &publisher, "1e665f9d").await.review_admission_recovered, 0);

    // Without an active merge request, the cycle cap continues limiting automatic review churn.
    db.set_merge_request_current_head_review(true).unwrap();
    let intent = db.active_merge_intent(&root, PR_URL).unwrap().unwrap();
    db.withdraw_merge_request(&root).unwrap();
    assert!(db.active_merge_intent(&root, PR_URL).unwrap().is_none(), "{intent:?}");
    assert_eq!(sweep(&db, &publisher, "1e665f9d").await.review_admission_recovered, 0);

    // With an active merge request and default-on flag, the sweep admits a review on 1e665f9d.
    db.record_merge_intent(&root, PR_URL, Some("1e665f9d")).unwrap();
    let outcome = sweep(&db, &publisher, "1e665f9d").await;
    assert_eq!(outcome.review_admission_recovered, 1, "{outcome:?}");
    let batches = batches_for(&db, &root);
    assert_eq!(
        batches,
        vec![
            (1, "977f5471".to_owned(), "completed".to_owned()),
            (1, "1e665f9d".to_owned(), "collecting".to_owned()),
        ]
    );
    // Subsequent sweep passes are idempotent once the current head has a live batch.
    assert_eq!(sweep(&db, &publisher, "1e665f9d").await.review_admission_recovered, 0);
}
