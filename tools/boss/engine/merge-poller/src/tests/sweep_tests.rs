use super::*;
use boss_observation_contracts::{CompletionRequests, ReviewBatchEnqueuer, StopOutcome};
use boss_protocol::{ExecutionKind, WorkExecution};
use boss_work_db::WorkDbTestCreators;
use boss_work_db::{CreateExecutionInput, ReviewBatchDispatch};
use std::sync::Mutex;

struct RecordingCompletionHandler {
    released: Mutex<Vec<String>>,
    /// `(root_task_id, pr_url, head_sha)` of every ready-for-a-person observation.
    ready: Mutex<Vec<(String, String, String)>>,
    conflicting_ready_enabled: bool,
    enqueuer: NoopReviewBatchEnqueuer,
}

impl Default for RecordingCompletionHandler {
    fn default() -> Self {
        Self {
            released: Mutex::new(Vec::new()),
            ready: Mutex::new(Vec::new()),
            conflicting_ready_enabled: true,
            enqueuer: NoopReviewBatchEnqueuer,
        }
    }
}

struct NoopReviewBatchEnqueuer;

#[async_trait]
impl ReviewBatchEnqueuer for NoopReviewBatchEnqueuer {
    async fn enqueue(
        &self,
        _work_db: &WorkDb,
        _work_item_id: &str,
        _repo_remote_url: &str,
        _pr_url: &str,
        _review_pool_size: usize,
    ) -> anyhow::Result<ReviewBatchDispatch> {
        unreachable!("review batch admission is not exercised in this fixture")
    }
}

#[async_trait]
impl CompletionRequests for RecordingCompletionHandler {
    fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
        Vec::new()
    }
    async fn recheck_background_nudge(&self, _execution_id: &str) -> Option<StopOutcome> {
        None
    }
    fn review_pool_size(&self) -> usize {
        0
    }
    async fn force_release(&self, execution_id: &str) {
        self.released.lock().unwrap().push(execution_id.to_owned());
    }
    async fn record_parent_pr_merge_cancellation(
        &self,
        _execution: &WorkExecution,
        _prior_status: ExecutionStatus,
        _chain_root_id: &str,
    ) {
    }
    async fn force_stop_execution(&self, _execution_id: &str) {}
    async fn recheck_for_pr(&self, _execution_id: &str) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    async fn recheck_for_pr_late(&self, _candidate: &crate::work::LatePrCandidate) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    fn reconcile_review_guide_source_from_probe(
        &self,
        _root_task_id: &str,
        _pr_url: &str,
        _base_sha: &str,
        _head_sha: &str,
        _observation_sequence: i64,
    ) {
    }
    fn review_guide_ready_from_probe(&self, root_task_id: &str, pr_url: &str, head_sha: &str) {
        self.ready
            .lock()
            .unwrap()
            .push((root_task_id.to_owned(), pr_url.to_owned(), head_sha.to_owned()));
    }
    fn review_guide_conflicting_ready_enabled(&self) -> bool {
        self.conflicting_ready_enabled
    }
    fn stacked_pr_auto_structuring_enabled(&self) -> bool {
        false
    }
    fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
        &self.enqueuer
    }
}

/// The poller tells the completion service a PR is ready for a person only
/// when its required checks are green and it has no conflict: a PR whose
/// checks are failing or still running, or that conflicts with its base, is
/// not something a guide should be generated for yet.
#[tokio::test]
async fn open_pr_is_reported_ready_for_a_guide_only_with_green_checks_and_no_conflict() {
    use boss_observation_contracts::{OpenPrCiStatus, OpenPrMergeability, OpenPrStatus};
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let cases = [
        ("clean", OpenPrMergeability::Clean, OpenPrCiStatus::Clean, true),
        ("in-flight", OpenPrMergeability::Clean, OpenPrCiStatus::InFlight, false),
        (
            "failing",
            OpenPrMergeability::Clean,
            OpenPrCiStatus::Failing { failures: Vec::new() },
            false,
        ),
        ("conflict", OpenPrMergeability::Conflict, OpenPrCiStatus::Clean, false),
        ("unknown", OpenPrMergeability::Unknown, OpenPrCiStatus::Clean, false),
    ];
    for (n, (label, mergeability, ci, expect_ready)) in cases.into_iter().enumerate() {
        let pr = format!("https://github.com/acme/widget/pull/{}", 100 + n);
        let (_product_id, chore_id) = make_chore_in_review(&db, label, &pr);
        let probe = StubProbe::new();
        probe.set_with_base_head(
            &pr,
            PrLifecycleState::Open(OpenPrStatus { mergeability, ci }),
            "base-sha",
            "head-sha",
        );
        let publisher = Arc::new(RecordingPublisher::default());
        let handler = RecordingCompletionHandler::default();
        let _ = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
        let ready = handler.ready.lock().unwrap().clone();
        let mine: Vec<_> = ready.iter().filter(|(_, url, _)| url == &pr).collect();
        if expect_ready {
            assert_eq!(
                mine,
                [&(chore_id.clone(), pr.clone(), "head-sha".to_owned())],
                "{label}: the PR's root and head are reported"
            );
        } else {
            assert!(mine.is_empty(), "{label}: not ready, but reported {mine:?}");
        }
    }
}

#[tokio::test]
async fn conflicting_pr_is_reported_ready_when_conflict_waits_on_human_and_flag_is_on() {
    use boss_observation_contracts::{OpenPrCiStatus, OpenPrMergeability, OpenPrStatus};
    use boss_work_db::ConflictResolutionInsertInput;

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();

    // 1. Deferred conflict with green CI: ready for human review.
    let pr_deferred = "https://github.com/acme/widget/pull/4900";
    let (product_id, deferred_chore) = make_chore_in_review(&db, "Deferred conflict PR", pr_deferred);
    db.record_conflict_deferral(ConflictResolutionInsertInput {
        product_id: product_id.clone(),
        work_item_id: deferred_chore.clone(),
        pr_url: pr_deferred.to_owned(),
        pr_number: 4900,
        head_branch: "boss/exec_deferred".to_owned(),
        base_branch: "main".to_owned(),
        base_sha_at_trigger: Some("base-sha".to_owned()),
        head_sha_before: Some("head-sha".to_owned()),
    })
    .unwrap();

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr_deferred,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::Clean,
        }),
        "base-sha",
        "head-sha",
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();
    let _ = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(
        *handler.ready.lock().unwrap(),
        vec![(deferred_chore.clone(), pr_deferred.to_owned(), "head-sha".to_owned())],
        "a deferred-conflict PR with green required checks sits in Review Ready and must get a guide"
    );

    // 2. Kill switch disabled: restores previous Clean-only behavior.
    let disabled_handler = RecordingCompletionHandler {
        conflicting_ready_enabled: false,
        ..Default::default()
    };
    let _ = run_one_pass(
        &db,
        probe.as_ref(),
        publisher.as_ref(),
        None,
        Some(&disabled_handler),
        None,
    )
    .await;
    assert!(
        disabled_handler.ready.lock().unwrap().is_empty(),
        "turning off review_guide_conflicting_ready must suppress conflicting ready notifications"
    );

    // 3. Once the deferral ends and an active (`pending`) conflict resolution starts,
    //    the PR is about to be rebased and must NOT trigger a guide on the conflicting head.
    db.end_conflict_deferral(&deferred_chore, boss_work_db::ConflictDeferralEnd::MergeRequested)
        .unwrap();
    db.insert_conflict_resolution(ConflictResolutionInsertInput {
        product_id: product_id.clone(),
        work_item_id: deferred_chore.clone(),
        pr_url: pr_deferred.to_owned(),
        pr_number: 4900,
        head_branch: "boss/exec_deferred".to_owned(),
        base_branch: "main".to_owned(),
        base_sha_at_trigger: Some("base-sha".to_owned()),
        head_sha_before: Some("head-sha".to_owned()),
    })
    .unwrap();
    let active_handler = RecordingCompletionHandler::default();
    let _ = run_one_pass(
        &db,
        probe.as_ref(),
        publisher.as_ref(),
        None,
        Some(&active_handler),
        None,
    )
    .await;
    assert!(
        active_handler.ready.lock().unwrap().is_empty(),
        "an active pending conflict resolution must suppress guide generation until the rebase lands"
    );
}

#[tokio::test]
async fn merged_pr_is_promoted_and_publishes_invalidation() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1";
    let (product_id, chore_id) = make_chore_in_review(&db, "C1", pr);

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.merged, 1);
    let evidence = db.get_merge_evidence(&chore_id).unwrap().unwrap();
    assert_eq!(evidence.canonical_pr_url, pr);
    assert_eq!(evidence.root_task_id, chore_id);

    let item = db.get_work_item(&chore_id).unwrap();
    match item {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Done);
            assert_eq!(t.pr_url.as_deref(), Some(pr));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let events = publisher.events.lock().await.clone();
    assert!(
        events
            .iter()
            .any(|(p, w, r)| p == &product_id && w == &chore_id && r == "pr_merged"),
        "expected pr_merged work-item event, got {events:?}",
    );
    assert!(
        !publisher.runtime_reasons().await.contains(&"pr_merged".to_owned()),
        "a merge moves the card between lanes: it must stay a full-board invalidation"
    );
}

#[tokio::test]
async fn merged_pr_cancels_live_review_guide_attempts() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/acme/widget/pull/9";
    let (_product_id, chore_id) = make_chore_in_review(&db, "guide-merge", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let (series, comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, pr, "base", "head");
    let attempt = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let attempt = db.dispatch_pr_review_guide_attempt(&attempt.id, &chore_id).unwrap();
    let execution_id = attempt.execution_id.clone().expect("dispatch binds an execution");

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(outcome.merged, 1);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(handler.released.lock().unwrap().clone(), vec![execution_id.clone()]);
    assert!(
        db.live_pr_review_guide_attempts_for_series(&series).unwrap().is_empty(),
        "a merged PR must cancel the in-flight review-guide attempt"
    );
}

#[tokio::test]
async fn repeated_merged_probe_on_human_driven_row_keeps_explicit_review_guide_alive() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/acme/widget/pull/11";
    let (_product_id, chore_id) = make_chore_in_review(&db, "guide-human-merged", pr);
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            human_driven: Some(true),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let (series, comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, pr, "base", "head");
    let initial = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let initial = db.dispatch_pr_review_guide_attempt(&initial.id, &chore_id).unwrap();
    let initial_execution_id = initial.execution_id.clone().expect("dispatch binds an execution");

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();
    let first_pass = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(first_pass.merged, 0, "human-driven row must stay in_review");
    assert_eq!(probe.call_count(pr), 1);
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(
        db.get_execution(&initial_execution_id).unwrap().status,
        ExecutionStatus::Cancelled,
        "first merged observation on a human-driven row must cancel live guides"
    );
    assert_eq!(handler.released.lock().unwrap().clone(), vec![initial_execution_id]);
    assert!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().is_empty());

    handler.released.lock().unwrap().clear();
    let explicit = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let explicit = db.dispatch_pr_review_guide_attempt(&explicit.id, &chore_id).unwrap();
    let explicit_execution_id = explicit.execution_id.clone().expect("dispatch binds an execution");

    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(
        probe.call_count(pr),
        2,
        "second pass must re-probe the human-driven row"
    );
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_ne!(
        db.get_execution(&explicit_execution_id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert!(handler.released.lock().unwrap().is_empty());
    assert_eq!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().len(), 1);
}

#[tokio::test]
async fn repeated_closed_unmerged_probe_on_human_driven_row_keeps_explicit_review_guide_alive() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/acme/widget/pull/12";
    let (_product_id, chore_id) = make_chore_in_review(&db, "guide-human-closed", pr);
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            human_driven: Some(true),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let (series, comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, pr, "base", "head");
    let initial = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let initial = db.dispatch_pr_review_guide_attempt(&initial.id, &chore_id).unwrap();
    let initial_execution_id = initial.execution_id.clone().expect("dispatch binds an execution");

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::ClosedUnmerged);
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();
    let first_pass = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(first_pass.closed_unmerged, 0, "human-driven row must stay in_review");
    assert_eq!(probe.call_count(pr), 1);
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(
        db.get_execution(&initial_execution_id).unwrap().status,
        ExecutionStatus::Cancelled,
        "first closed-unmerged observation on a human-driven row must cancel live guides"
    );
    assert_eq!(handler.released.lock().unwrap().clone(), vec![initial_execution_id]);
    assert!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().is_empty());

    handler.released.lock().unwrap().clear();
    let explicit = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let explicit = db.dispatch_pr_review_guide_attempt(&explicit.id, &chore_id).unwrap();
    let explicit_execution_id = explicit.execution_id.clone().expect("dispatch binds an execution");

    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(
        probe.call_count(pr),
        2,
        "second pass must re-probe the human-driven row"
    );
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_ne!(
        db.get_execution(&explicit_execution_id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert!(handler.released.lock().unwrap().is_empty());
    assert_eq!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().len(), 1);
}

#[tokio::test]
async fn repeated_merged_probe_on_non_default_base_keeps_explicit_review_guide_alive() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/acme/widget/pull/13";
    let (_product_id, chore_id) = make_chore_in_review(&db, "guide-non-default-base", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let (series, comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, pr, "base", "head");
    let initial = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let initial = db.dispatch_pr_review_guide_attempt(&initial.id, &chore_id).unwrap();
    let initial_execution_id = initial.execution_id.clone().expect("dispatch binds an execution");

    let probe = StubProbe::new();
    probe.set_probe(
        pr,
        PrLifecycleProbe::builder()
            .url(pr.to_owned())
            .state(PrLifecycleState::Merged)
            .base_ref_name("release")
            .base_branch_error("PR targets `release`, not default branch `main`")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build(),
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();
    let first_pass = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(first_pass.merged, 0, "non-default-base merge must stay in_review");
    assert_eq!(probe.call_count(pr), 1);
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    let disposition: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT disposition FROM pr_review_guide_terminal_observations WHERE root_task_id = ?1",
            [&chore_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        disposition, "merged_unlanded",
        "a refused base must not read as a closed PR"
    );
    assert_eq!(
        db.get_execution(&initial_execution_id).unwrap().status,
        ExecutionStatus::Cancelled,
        "first merged observation into a non-default base must cancel live guides"
    );
    assert_eq!(handler.released.lock().unwrap().clone(), vec![initial_execution_id]);
    assert!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().is_empty());

    handler.released.lock().unwrap().clear();
    let explicit = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let explicit = db.dispatch_pr_review_guide_attempt(&explicit.id, &chore_id).unwrap();
    let explicit_execution_id = explicit.execution_id.clone().expect("dispatch binds an execution");

    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(
        probe.call_count(pr),
        2,
        "second pass must re-probe the non-default-base row"
    );
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_ne!(
        db.get_execution(&explicit_execution_id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert!(handler.released.lock().unwrap().is_empty());
    assert_eq!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().len(), 1);
}

#[tokio::test]
async fn closed_unmerged_pr_cancels_live_review_guide_attempts() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/acme/widget/pull/10";
    let (_product_id, chore_id) = make_chore_in_review(&db, "guide-close", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let (series, comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, pr, "base", "head");
    let attempt = db.create_pr_review_guide_attempt(&series, &comparison, "test").unwrap();
    let attempt = db.dispatch_pr_review_guide_attempt(&attempt.id, &chore_id).unwrap();
    let execution_id = attempt.execution_id.clone().expect("dispatch binds an execution");

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::ClosedUnmerged);
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();
    let _ = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(handler.released.lock().unwrap().clone(), vec![execution_id.clone()]);
    assert!(
        db.live_pr_review_guide_attempts_for_series(&series).unwrap().is_empty(),
        "a closed-unmerged PR must cancel the in-flight review-guide attempt"
    );
}

#[tokio::test]
async fn delayed_terminal_observation_force_releases_only_the_observed_pr() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let old_pr = "https://github.com/acme/widget/pull/9";
    let new_pr = "https://github.com/acme/widget/pull/11";
    let (_product_id, chore_id) = make_chore_in_review(&db, "guide-rebind", new_pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let (old_series, old_comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, old_pr, "base", "head");
    let old = db
        .create_pr_review_guide_attempt(&old_series, &old_comparison, "test")
        .unwrap();
    let old = db.dispatch_pr_review_guide_attempt(&old.id, &chore_id).unwrap();
    let old_execution = old.execution_id.clone().expect("dispatch binds an execution");
    let (new_series, new_comparison) =
        crate::work::test_support::seed_review_guide_series_for_pr(&db, &chore_id, new_pr, "base-b", "head-b");
    let new = db
        .create_pr_review_guide_attempt(&new_series, &new_comparison, "test")
        .unwrap();
    let new = db.dispatch_pr_review_guide_attempt(&new.id, &chore_id).unwrap();
    let new_execution = new.execution_id.clone().expect("dispatch binds an execution");

    let handler = RecordingCompletionHandler::default();
    crate::sweep::stop_live_review_guides(
        &db,
        Some(&handler),
        &chore_id,
        old_pr,
        crate::work::PrTerminalDisposition::Merged,
        "parent PR merged",
    )
    .await;
    assert_eq!(handler.released.lock().unwrap().clone(), vec![old_execution.clone()]);
    assert_eq!(
        db.get_execution(&old_execution).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(db.get_execution(&new_execution).unwrap().status, ExecutionStatus::Ready);
    assert!(
        db.live_pr_review_guide_attempts_for_series(&old_series)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.live_pr_review_guide_attempts_for_series(&new_series).unwrap().len(),
        1
    );
}

#[tokio::test]
async fn late_merge_probe_records_evidence_for_a_manually_completed_task() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1";
    let (product_id, chore_id) = make_chore_in_review(&db, "late merge", pr);
    let candidate = PendingMergeCheck {
        work_item_id: chore_id.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&chore_id])
        .unwrap();
    assert!(db.get_merge_evidence(&chore_id).unwrap().is_none());
    let mut probe = probe_ci_clean(pr, "merged-head");
    probe.state = PrLifecycleState::Merged;
    let publisher = RecordingPublisher::default();
    assert!(!crate::sweep::mark_merged(&db, &publisher, None, &candidate, &probe).await);
    let evidence = db.get_merge_evidence(&chore_id).unwrap().unwrap();
    assert!(!crate::sweep::mark_merged(&db, &publisher, None, &candidate, &probe).await);
    assert_eq!(db.get_merge_evidence(&chore_id).unwrap(), Some(evidence));
    assert_eq!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .filter(|(_, id, reason)| id == &chore_id && reason == "pr_merge_observed")
            .count(),
        1
    );
}

#[tokio::test]
async fn stale_merge_probe_preserves_the_rebound_pr_and_queue() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let old_pr = "https://github.com/foo/bar/pull/1";
    let new_pr = "https://github.com/foo/bar/pull/2";
    let (product_id, chore_id) = make_chore_in_review(&db, "rebound", old_pr);
    let candidate = PendingMergeCheck {
        work_item_id: chore_id.clone(),
        product_id,
        pr_url: old_pr.to_owned(),
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, merge_queue_state = 'queued' WHERE id = ?1",
            rusqlite::params![chore_id, new_pr],
        )
        .unwrap();
    let mut probe = probe_ci_clean(old_pr, "old-head");
    probe.state = PrLifecycleState::Merged;
    let publisher = RecordingPublisher::default();
    assert!(!crate::sweep::mark_merged(&db, &publisher, None, &candidate, &probe).await);
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.pr_url.as_deref(), Some(new_pr));
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(task.merge_queue_state.as_deref(), Some("queued"));
    assert!(db.get_merge_evidence(&chore_id).unwrap().is_none());
    assert!(publisher.events.lock().await.is_empty());
}

#[tokio::test]
async fn open_clean_pr_leaves_chore_in_review() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2";
    let (_pid, chore_id) = make_chore_in_review(&db, "C2", pr);

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.merged, 0);
    assert_eq!(outcome.conflict_flagged, 0);
    // No `blocked: merge_conflict` row in the corpus, so the clean
    // signal hits nothing on the resolve side either.
    assert_eq!(outcome.conflict_cleared, 0);
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::InReview),
        other => panic!("expected chore, got {other:?}"),
    }
    // Only poll-state housekeeping events are allowed; no lifecycle flip.
    assert!(publisher.lifecycle_reasons().await.is_empty());
}

/// Comment-intent-classification design §"Reconciliation" (task 2c):
/// a comment addressed by this chore's `[Revise]` batch must reopen
/// when the chore's PR closes without merging — the minimal
/// comment-only hook that predates the full
/// `chore-lifecycle-pr-closed-unmerged` retire path. The reopen must
/// survive that retire firing in the same sweep: the chore's own
/// status transitions to `done` below, but the comment stays reopened
/// rather than being immediately re-resolved by the retire.
#[tokio::test]
async fn closed_unmerged_pr_reopens_addressed_comments() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/3";
    let (product_id, chore_id) = make_chore_in_review(&db, "C3", pr);

    let comment = db
        .create_comment(CreateCommentInput {
            artifact_kind: "pr_doc".to_owned(),
            artifact_id: "pr_doc:git@github.com:foo/bar.git:branch:doc.md".to_owned(),
            doc_version: "v0".to_owned(),
            anchor: CommentAnchor {
                exact: "x".to_owned(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: "please change x".to_owned(),
            author: "user:test@example.com".to_owned(),
            plain_text_projection_version: 1,
        })
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_comments SET status = 'in_revision', revise_task_id = ?1 WHERE id = ?2",
            rusqlite::params![chore_id, comment.id],
        )
        .unwrap();
    }

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::ClosedUnmerged);
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.comments_reopened, 1);
    assert_eq!(outcome.merged, 0);
    assert_eq!(outcome.closed_unmerged, 1);

    let reloaded = db.get_comment(&comment.id).unwrap().unwrap();
    assert_eq!(reloaded.status, "active");
    assert!(reloaded.revise_task_id.is_none());
    assert!(
        reloaded.reopened_at.is_some(),
        "reopened comment must stamp reopened_at so the sidebar can render the Reopened chip"
    );

    // The chore itself is retired to `done` — a closed-unmerged PR is a
    // definitive human signal that this attempt is over
    // (`chore-lifecycle-pr-closed-unmerged.md`).
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }

    let events = publisher.events.lock().await.clone();
    assert!(
        events
            .iter()
            .any(|(p, w, r)| p == &product_id && w == &chore_id && r == "comments_reopened_on_pr_closed_unmerged"),
        "expected comments_reopened_on_pr_closed_unmerged event, got {events:?}",
    );
}

/// `chore-lifecycle-pr-closed-unmerged.md`: a chore bound to a PR that
/// gets closed without merging must retire to `done` on the next
/// merge-poller tick — the on-close counterpart to
/// `merged_pr_is_promoted_and_publishes_invalidation` above. No redo
/// execution is spawned; PR closure is a definitive human signal.
#[tokio::test]
async fn closed_unmerged_pr_retires_chore_to_done() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/5";
    let (product_id, chore_id) = make_chore_in_review(&db, "C5", pr);

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::ClosedUnmerged);
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.closed_unmerged, 1);
    assert_eq!(outcome.merged, 0, "closed-unmerged must not count as a merge");

    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Done);
            assert_eq!(t.pr_url.as_deref(), Some(pr));
        }
        other => panic!("expected chore, got {other:?}"),
    }

    let events = publisher.events.lock().await.clone();
    assert!(
        events
            .iter()
            .any(|(p, w, r)| p == &product_id && w == &chore_id && r == "pr_closed_unmerged"),
        "expected pr_closed_unmerged work-item event, got {events:?}",
    );

    // Idempotency: a second pass over the same (now-done) row must not
    // double-count or error, mirroring the merge path's idempotency.
    let outcome2 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome2.closed_unmerged, 0);
}

#[tokio::test]
async fn probe_failure_does_not_crash_or_promote() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr_a = "https://github.com/foo/bar/pull/3";
    let pr_b = "https://github.com/foo/bar/pull/4";
    let (_pa, chore_a) = make_chore_in_review(&db, "Cerr", pr_a);
    let (_pb, chore_b) = make_chore_in_review(&db, "Cok", pr_b);

    let probe = StubProbe::new();
    probe.set_err(pr_a, "auth broken");
    probe.set(pr_b, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());

    // The error on pr_a must not prevent pr_b from being promoted.
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.merged, 1);
    match db.get_work_item(&chore_a).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::InReview),
        other => panic!("expected chore, got {other:?}"),
    }
    match db.get_work_item(&chore_b).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn merged_pr_promotes_project_task_to_done() {
    // Regression for the bug where the poller's SQL filter only
    // matched `kind = 'chore'`, leaving Performance project_tasks
    // stuck in `in_review` after their PRs landed (2026-05-07).
    // A `kind = 'project_task'` row with a merged PR must be
    // promoted by the same sweep that handles chores.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr_chore = "https://github.com/foo/bar/pull/100";
    let pr_proj = "https://github.com/foo/bar/pull/101";
    let (_pid_c, chore_id) = make_chore_in_review(&db, "Cmix", pr_chore);
    let (project_product_id, project_task_id) = make_project_task_in_review(&db, "PTmix", pr_proj);

    let probe = StubProbe::new();
    probe.set(pr_chore, PrLifecycleState::Merged);
    probe.set(pr_proj, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());

    // Both kinds are mergeable, so a single sweep should promote
    // both rows — the project_task one being the regression case.
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        outcome.merged, 2,
        "merge poller must sweep both chore and project_task rows",
    );

    match db.get_work_item(&project_task_id).unwrap() {
        WorkItem::Task(t) => {
            assert_eq!(t.kind, TaskKind::ProjectTask);
            assert_eq!(t.status, TaskStatus::Done);
            assert_eq!(t.pr_url.as_deref(), Some(pr_proj));
        }
        other => panic!("expected project_task, got {other:?}"),
    }
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
    let work_events = publisher.events.lock().await.clone();
    assert!(
        work_events
            .iter()
            .any(|(p, w, r)| p == &project_product_id && w == &project_task_id && r == "pr_merged"),
        "expected pr_merged work-item event for project_task, got {work_events:?}",
    );
}

#[tokio::test]
async fn unmerged_project_task_pr_stays_in_review() {
    // The same negative path as `open_clean_pr_leaves_chore_in_review`,
    // but for `kind = 'project_task'`. Guards against a future
    // change that filters back down to chores only.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/200";
    let (_pid, project_task_id) = make_project_task_in_review(&db, "PTopen", pr);

    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.total_transitions(), 0);
    match db.get_work_item(&project_task_id).unwrap() {
        WorkItem::Task(t) => assert_eq!(t.status, TaskStatus::InReview),
        other => panic!("expected project_task, got {other:?}"),
    }
    assert!(publisher.lifecycle_reasons().await.is_empty());
}

#[tokio::test]
async fn empty_corpus_is_skipped() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // No chores in review at all → no work, no errors, no events.
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.total_transitions(), 0);
    assert!(publisher.lifecycle_reasons().await.is_empty());
}

/// Adaptive-per-PR-timer follow-up (doc §9 item 3): `reconcile_one`
/// must scope the sweep to exactly the named PR, leaving every other
/// in-review candidate untouched even though it's probed as merged too.
#[tokio::test]
async fn reconcile_one_scopes_to_named_pr_only() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr1 = "https://github.com/foo/bar/pull/301";
    let pr2 = "https://github.com/foo/bar/pull/302";
    let (_p1, chore1) = make_chore_in_review(&db, "C301", pr1);
    let (_p2, chore2) = make_chore_in_review(&db, "C302", pr2);

    let probe = StubProbe::new();
    probe.set(pr1, PrLifecycleState::Merged);
    probe.set(pr2, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());

    let (outcome, tier) = reconcile_one(&db, probe.as_ref(), publisher.as_ref(), None, None, None, pr1).await;
    assert_eq!(outcome.merged, 1);
    // Merged is a terminal state: the PR has just been transitioned out
    // of every candidate list, so `poll_tier_for_probe` returns `None`
    // and the caller drops it from the adaptive schedule instead of
    // spending another probe to re-confirm a fact that can't change.
    assert_eq!(tier, None);

    match db.get_work_item(&chore1).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
    // The other in-review PR must be untouched even though the stub
    // probe would also report it merged.
    match db.get_work_item(&chore2).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::InReview),
        other => panic!("expected chore, got {other:?}"),
    }
}

/// A PR that isn't a live candidate on any of `reconcile_one`'s four
/// scoped lists (merged/closed/never known to this DB) must be a
/// pure no-op — no probe call, no tier, so the caller stops tracking
/// it until the next full sweep rediscovers it.
#[tokio::test]
async fn reconcile_one_returns_no_tier_for_unknown_pr() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    let (outcome, tier) = reconcile_one(
        &db,
        probe.as_ref(),
        publisher.as_ref(),
        None,
        None,
        None,
        "https://github.com/foo/bar/pull/999",
    )
    .await;
    assert_eq!(outcome.total_transitions(), 0);
    assert_eq!(tier, None);
}

#[tokio::test]
async fn stranded_list_excludes_parent_without_remediation_ownership() {
    // A `blocked: NULL` parent with a bound PR and an empty signal set but
    // NO conflict/ci remediation history is not the remediation flow's to
    // recover (it could be any non-remediation block); it must not surface.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/3077";
    let (_p, chore) = make_chore_in_review(&db, "NoRem", pr);
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some(String::new()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    assert!(
        db.list_chores_stranded_blocked_remediation().unwrap().is_empty(),
        "no remediation ownership ⇒ not a remediation orphan",
    );
}

#[tokio::test]
async fn recanonicalize_blocked_only_claims_null_reason_blocked_rows() {
    // The re-canonicalisation guard only re-claims a genuinely-orphaned
    // `blocked: NULL` row; it never disturbs an `in_review` row or
    // overwrites a foreign `blocked_reason` (e.g. `dependency`).
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/4077";
    let (_p, chore) = make_chore_in_review(&db, "Recanon", pr);

    // in_review row → guard requires status='blocked' → no-op.
    assert!(
        db.recanonicalize_blocked_merge_conflict(&chore, pr).unwrap().is_none(),
        "must not claim an in_review row",
    );

    // blocked: dependency row → guard requires NULL reason → no-op.
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some("dependency".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    assert!(
        db.recanonicalize_blocked_ci_failure(&chore, pr).unwrap().is_none(),
        "must not overwrite a foreign blocked_reason",
    );
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.blocked_reason.as_deref(), Some("dependency")),
        other => panic!("expected chore, got {other:?}"),
    }

    // blocked: NULL row → claimed → merge_conflict + signal armed.
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some(String::new()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let updated = db
        .recanonicalize_blocked_merge_conflict(&chore, pr)
        .unwrap()
        .expect("claims the null-reason blocked row");
    assert_eq!(updated.status, TaskStatus::Blocked);
    assert_eq!(updated.blocked_reason.as_deref(), Some("merge_conflict"));
    assert!(
        db.active_blocked_signals(&chore)
            .unwrap()
            .iter()
            .any(|s| s.reason == "merge_conflict"),
        "signal armed on re-canonicalisation",
    );

    // pr_url mismatch → guard miss.
    assert!(
        db.recanonicalize_blocked_merge_conflict(&chore, "https://github.com/foo/bar/pull/999")
            .unwrap()
            .is_none(),
        "pr_url mismatch must miss the guard",
    );
}

#[tokio::test]
async fn sweep_drives_full_ci_failure_cycle() {
    // End-to-end through `run_one_pass`.
    // Pass 1: probe says CI failing → flip to blocked: ci_failure.
    // Pass 2: same probe (idempotent) → no transition.
    // Pass 3: probe flips to CI clean (after the worker pushed) →
    // retire path runs through the blocked_ci slice.
    // Pass 4: same retire (idempotent) → no transition.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/700";
    let (product, chore) = make_chore_in_review(&db, "Ccycle-ci", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // Pass 1.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-1")));
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.ci_flagged, 1, "first sweep must run the CI remediation flow");
    assert_eq!(outcome.conflict_flagged, 0);
    // Unified in_review model (#1007 parity): the parent STAYS in_review
    // while the engine-triggered CI-fix revision is in flight; an active
    // `ci_failure` blocked-signal row keeps the retire path armed.
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::InReview);
            assert!(t.blocked_reason.is_none());
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(
        db.active_blocked_signals(&chore)
            .unwrap()
            .iter()
            .any(|s| s.reason == "ci_failure"),
        "an active ci_failure signal must keep the retire path armed",
    );

    // Pass 2: probe still reports the same failure.
    let outcome2 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome2.total_transitions(), 0, "idempotent re-probe must not re-fire",);

    // Pass 3: CI is clean. The blocked_ci slice picks the row up.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-1")));
    let outcome3 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome3.ci_cleared, 1, "next clean probe must retire");
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::InReview);
            assert!(t.blocked_reason.is_none());
        }
        other => panic!("expected chore, got {other:?}"),
    }

    // Pass 4: idempotent retire.
    let outcome4 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome4.total_transitions(), 0);

    // Event trail: parent never enters `blocked` in the in_review model, so
    // only "ci_revision_in_flight" fires (pass 1). "ci_failure_resolved" is
    // NOT emitted when the parent stayed in_review throughout — symmetric
    // with the conflict path (merge_conflict_resolved is also suppressed
    // when the parent never blocked). Poll-state events excluded.
    let reasons: Vec<String> = publisher
        .events
        .lock()
        .await
        .iter()
        .filter(|(p, w, r)| p == &product && w == &chore && r != "pr_poll_state_updated")
        .map(|(_, _, r)| r.clone())
        .collect();
    assert_eq!(reasons, vec!["ci_revision_in_flight".to_owned()],);
}

/// When the CI-remediation attempt budget is exhausted, `run_one_pass`
/// must (1) flip the parent to `blocked: ci_failure_exhausted`, (2) emit
/// the `CiRemediationExhausted` frontend event, and (3) create a
/// work-item-scoped `ci_remediation_exhausted` attention item so the
/// operator knows automated remediation gave up and why.
#[tokio::test]
async fn budget_exhausted_surfaces_attention_item() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    let pr = "https://github.com/foo/bar/pull/888";
    let (_product_id, chore) = make_chore_in_review(&db, "C-exhaust", pr);

    // Pre-consume the default budget of 3 so the next detection
    // sees `used (3) >= budget (3)` and hits the exhausted path.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE tasks SET ci_attempts_used = 3 WHERE id = ?1",
            rusqlite::params![chore],
        )
        .unwrap();
    }

    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-exhaust")));
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        outcome.ci_flagged, 1,
        "budget-exhausted path still counts as a ci_flagged transition",
    );

    // Parent must be in blocked: ci_failure_exhausted.
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Blocked);
            assert_eq!(
                t.blocked_reason.as_deref(),
                Some("ci_failure_exhausted"),
                "blocked_reason must be ci_failure_exhausted when budget is spent",
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }

    // A work-item-scoped attention item must have been created.
    let items = db.list_attention_items_for_work_item(&chore).unwrap();
    assert_eq!(
        items.len(),
        1,
        "exactly one attention item should be filed on budget exhaustion",
    );
    let item = &items[0];
    assert_eq!(
        item.kind, "ci_remediation_exhausted",
        "attention item must carry the ci_remediation_exhausted kind",
    );
    assert!(
        item.work_item_id.as_deref() == Some(&chore),
        "attention item must be work-item-scoped (no execution_id)",
    );
    assert!(
        item.execution_id.is_none(),
        "attention item must not be bound to an execution",
    );
    assert!(
        item.body_markdown.contains(pr),
        "attention body must include the PR URL",
    );
    assert!(
        item.body_markdown.contains("ci/test"),
        "attention body must include the failing check name",
    );

    // The AttentionItemCreated frontend event must also have been emitted.
    let fe = publisher.typed_events.lock().await;
    let exhausted = fe
        .iter()
        .filter(|(_, e)| matches!(e, boss_protocol::FrontendEvent::CiRemediationExhausted { .. }))
        .count();
    assert_eq!(exhausted, 1, "CiRemediationExhausted event must be emitted");
    let attention_created = fe
        .iter()
        .filter(|(_, e)| matches!(e, boss_protocol::FrontendEvent::AttentionItemCreated { .. }))
        .count();
    assert_eq!(
        attention_created, 1,
        "AttentionItemCreated event must be emitted alongside the exhausted event",
    );
}

/// Drives the CI state machine through the full lifecycle and pins three
/// invariants:
///
///   1. PENDING != FAILING. A pure `InFlight` rollup (no failing leaf at
///      all) must NOT read as failing: no remediation revision spawned, no
///      `ci_failure` signal armed, `ci_attempts_used` stays 0, and the
///      persisted `ci_required_state` is `"in_progress"` — never `"fail"`.
///      (Note: a rollup with a *terminal* failing leaf + a still-running
///      check now correctly classifies as `Failing` immediately — see the
///      prior fast-fail fix and `fast-check terminal fail + slow check
///      running` matrix case. This test uses a pure in-flight probe with
///      no failing leaves at all.)
///   2. A `Failing` probe spawns exactly one remediation and the attempt
///      counter agrees (`ci_attempts_used == 1`, active attempt exists).
///      This is the accounting invariant the bug report saw violated
///      (counter 0 while a revision existed).
///   3. SUCCESS AFTER FAILING RECONCILES. A clean probe retires the
///      attempt, snaps the counter back to 0, and writes
///      `ci_required_state = "success"`.
#[tokio::test]
async fn inflight_ci_does_not_spawn_until_failure_is_terminal_then_reconciles() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1143";
    let (_product, chore) = make_chore_in_review(&db, "C-inflight-gate", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // --- Pass 1: CI is still running (InFlight) with NO failing leaf yet.
    // A pure all-in-progress rollup must not spawn a remediation. ---
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_in_flight(pr, "head-1")));
    let out1 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        out1.ci_flagged, 0,
        "InFlight (non-terminal) CI must NOT spawn a remediation revision",
    );
    assert_eq!(
        out1.total_transitions(),
        0,
        "InFlight CI must not flip the parent or arm any signal",
    );
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::InReview, "parent stays in_review while CI runs");
            assert!(t.blocked_reason.is_none());
            assert_eq!(
                t.ci_required_state.as_deref(),
                Some("in_progress"),
                "pending != failing: an in-flight rollup persists as 'in_progress', never 'fail'",
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(
        db.active_blocked_signals(&chore).unwrap().is_empty(),
        "no ci_failure signal may be armed while CI is non-terminal",
    );
    assert!(
        db.active_ci_remediation_for_work_item(&chore).unwrap().is_none(),
        "no remediation attempt may exist for a non-terminal rollup",
    );
    assert_eq!(
        db.get_ci_attempts_used(&chore).unwrap(),
        0,
        "the budget counter must not be consumed by an in-flight rollup",
    );

    // --- Pass 2: CI terminalizes to a genuine failure. NOW the spawn
    // gate is satisfied and exactly one remediation fires. ---
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-1")));
    let out2 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        out2.ci_flagged, 1,
        "a terminal failed rollup must spawn exactly one remediation",
    );
    assert!(
        db.active_blocked_signals(&chore)
            .unwrap()
            .iter()
            .any(|s| s.reason == "ci_failure"),
        "a terminal failure arms the ci_failure signal",
    );
    assert!(
        db.active_ci_remediation_for_work_item(&chore).unwrap().is_some(),
        "a terminal failure creates an active remediation attempt",
    );
    assert_eq!(
        db.get_ci_attempts_used(&chore).unwrap(),
        1,
        "the attempt counter must agree with the spawned revision (no 0-while-revision-exists drift)",
    );
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => assert_eq!(
            t.ci_required_state.as_deref(),
            Some("fail"),
            "a terminal failed rollup persists as 'fail'",
        ),
        other => panic!("expected chore, got {other:?}"),
    }

    // --- Pass 3: CI recovers to green. The attempt retires, the counter
    // resets, and the persisted state reconciles to success. ---
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-1")));
    let out3 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(out3.ci_cleared, 1, "a clean probe must retire the remediation");
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::InReview);
            assert!(t.blocked_reason.is_none());
            assert_eq!(
                t.ci_required_state.as_deref(),
                Some("success"),
                "success after failing reconciles to success",
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(
        db.active_ci_remediation_for_work_item(&chore).unwrap().is_none(),
        "the remediation attempt must be retired once CI is green",
    );
    assert_eq!(
        db.get_ci_attempts_used(&chore).unwrap(),
        0,
        "a successful cycle resets the budget counter",
    );
}

#[tokio::test]
async fn list_chores_blocked_on_ci_failure_filters_correctly() {
    // The query returns only rows in
    // `blocked: ci_failure` or `ci_failure_exhausted` with a
    // `pr_url`, and excludes everything else (in_review,
    // blocked-on-other-reasons, soft-deleted, no-pr).
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr_ci = "https://github.com/foo/bar/pull/800";
    let pr_exh = "https://github.com/foo/bar/pull/801";
    let pr_mc = "https://github.com/foo/bar/pull/802";
    let pr_ir = "https://github.com/foo/bar/pull/803";

    let (_p_ci, ci_chore) = make_chore_in_review(&db, "C-ci", pr_ci);
    let (_p_exh, exh_chore) = make_chore_in_review(&db, "C-exh", pr_exh);
    let (_p_mc, mc_chore) = make_chore_in_review(&db, "C-mc", pr_mc);
    let (_p_ir, _ir_chore) = make_chore_in_review(&db, "C-ir", pr_ir);

    db.mark_chore_blocked_ci_failure(&ci_chore, pr_ci, None).unwrap();
    db.mark_chore_blocked_ci_failure_exhausted(&exh_chore, pr_exh).unwrap();
    db.mark_chore_blocked_merge_conflict(&mc_chore, pr_mc).unwrap();

    let listed = db.list_chores_blocked_on_ci_failure().unwrap();
    let ids: std::collections::HashSet<String> = listed.iter().map(|c| c.work_item_id.clone()).collect();
    assert!(ids.contains(&ci_chore), "ci_failure row must be listed; got {ids:?}",);
    assert!(
        ids.contains(&exh_chore),
        "ci_failure_exhausted row must be listed; got {ids:?}",
    );
    assert!(
        !ids.contains(&mc_chore),
        "merge_conflict row must NOT be in the CI list; got {ids:?}",
    );
    // The in_review row stays out (it doesn't satisfy
    // `status='blocked'`).
    assert_eq!(listed.len(), 2, "exactly two CI-blocked rows should be returned",);
}

/// A
/// chore that carries only the `ci_failure` signal is routed to
/// the CI retire path. Budget reset is observable: a chore
/// with `ci_attempts_used = 2` lands at 0 after the cycle.
#[tokio::test]
async fn polymorphic_clear_routes_ci_failure_signal_and_resets_budget() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/911";
    let (_product_id, chore) = make_chore_in_review(&db, "C-ci-only", pr);

    // Stage ci_failure only (the production detect path would do
    // this via `on_ci_failure_detected` → `mark_chore_blocked_ci_failure`).
    db.mark_chore_blocked_ci_failure(&chore, pr, None).unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE tasks SET ci_attempts_used = 2 WHERE id = ?1",
            rusqlite::params![chore],
        )
        .unwrap();
    }
    let staged: Vec<String> = db
        .active_blocked_signals(&chore)
        .unwrap()
        .into_iter()
        .map(|s| s.reason)
        .collect();
    assert_eq!(staged, vec!["ci_failure".to_owned()]);

    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.ci_cleared, 1, "polymorphic dispatch fired on_ci_resolved");
    assert_eq!(
        outcome.conflict_cleared, 0,
        "no merge_conflict signal => no conflict retire"
    );

    let active = db.active_blocked_signals(&chore).unwrap();
    assert!(active.is_empty(), "ci_failure signal cleared; got {active:?}");
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::InReview);
            assert_eq!(t.ci_attempts_used, 0, "full cycle resets budget to 0",);
        }
        other => panic!("expected chore, got {other:?}"),
    }
}

/// Once a fix push advances the PR head beyond the head attributed to the
/// queue event, the old queue attempt must retire before failure detection
/// evaluates the new head.
#[tokio::test]
async fn advanced_pr_head_retires_queue_attempt_and_new_failure_mints_again() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // Coordinator closed, so the new failure mints a fix instead of waiting
    // for a judgement.
    db.set_bg_coordinator_available(false).unwrap();
    let pr = "https://github.com/foo/bar/pull/2650";
    let (product_id, chore) = make_chore_in_review(&db, "C-queue-reaper", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "original-pr-head",
            "synthetic-queue-commit",
            None,
            &[RequiredCheckFailure {
                job_key: None,
                name: "ci/test".to_owned(),
                conclusion: "FAILURE".to_owned(),
                target_url: "https://buildkite.com/foo/bar/builds/1".to_owned(),
                provider: CiProvider::Buildkite,
                provider_job_id: Some("job-old".to_owned()),
            }],
        )
        .await
    );
    let old_attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("queue attempt");
    let old_revision = old_attempt.revision_task_id.clone().expect("queue fix revision");

    // The revision worker has finished its push. The attempt intentionally
    // remains pending until the merge poller observes the new PR head.
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed',
             pr_head_before = 'original-pr-head', pr_head_after = 'new-pr-head'
         WHERE work_item_id = ?1",
        rusqlite::params![&old_revision],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
        rusqlite::params![&old_revision],
    )
    .unwrap();

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".to_owned(),
                    conclusion: "FAILURE".to_owned(),
                    target_url: "https://buildkite.com/foo/bar/builds/2".to_owned(),
                    provider: CiProvider::Buildkite,
                    provider_job_id: Some("job-new".to_owned()),
                }],
            },
        }),
        "base-head",
        "new-pr-head",
    );
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        outcome.ci_flagged, 1,
        "the new failing head must mint another remediation"
    );

    let attempts = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().any(|a| {
        a.id == old_attempt.id
            && a.status == "abandoned"
            && a.failure_reason.as_deref() == Some("merge_queue_trigger_superseded")
    }));
    assert!(attempts.iter().any(|a| {
        a.head_sha_at_trigger == "new-pr-head"
            && a.failure_kind.as_deref() == Some("pr_branch_ci")
            && a.status == "pending"
    }));
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 2);
}

/// The production wiring seam for Trunk queue adoption: `sweep_one` must
/// actually call [`crate::trunk_queue_adopt::adopt_unattributed_trunk_queue_episode`]
/// for an open PR and count what it adopted.
///
/// Every other test of this feature calls the adopt function directly, so
/// none of them notices if the call is moved out of the `Open` arm or
/// dropped: the field would silently stay `None`, nothing would ever be
/// adopted, and the queue poller's candidate set would go back to "episodes
/// Boss started" — the original bug — with a green test suite.
#[tokio::test]
async fn sweep_adopts_a_trunk_queue_eviction_and_counts_it() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/brianduff/flunge/pull/1156";
    let (product_id, chore) = make_chore_in_review(&db, "C-trunk-adopt", pr);
    db.set_product_merge_mechanism(&product_id, Some("trunk_queue"))
        .unwrap();
    let publisher = Arc::new(RecordingPublisher::default());

    let probe = StubProbe::new();
    let mut evicted = PrLifecycleProbe::builder()
        .url(pr.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .head_ref_oid("a898daa34a0151810ec44b2d69722f5df21119dd")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    evicted.trunk_queue_check_failure = Some(TrunkQueueCheckFailure {
        name: "Trunk Merge Queue (main)".to_owned(),
        conclusion: "FAILURE".to_owned(),
        details_url: "https://app.trunk.io/flunge/merge-queue/c1478ade/1156".to_owned(),
        completed_at: Some(
            chrono::DateTime::from_timestamp(boss_engine_utils::epoch_time::now_epoch_secs() - 120, 0)
                .unwrap()
                .to_rfc3339(),
        ),
    });
    probe.states.lock().unwrap().insert(pr.into(), Ok(evicted));

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        outcome.trunk_episodes_adopted, 1,
        "the sweep must adopt the eviction, not just carry the field on the probe",
    );

    // The adopted row is what makes the episode enumerable by the Trunk
    // queue poller, which is the entire point of adopting.
    let listed = db.list_active_trunk_merge_intents().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].intent.work_item_id, chore);
    assert_eq!(listed[0].intent.target_branch, "main");
    assert!(
        listed[0].intent.adopted_at_head_sha.is_some(),
        "provenance: a non-NULL head sha distinguishes an adopted episode from a merge click",
    );

    // A second pass observes the same still-failed leaf and must not adopt
    // it again.
    let second = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(second.trunk_episodes_adopted, 0);
    assert_eq!(db.list_active_trunk_merge_intents().unwrap().len(), 1);
}

// ── Bug B: late PR recovery ─────────────────────────────────────────────

#[tokio::test]
async fn run_one_pass_does_not_query_late_pr_candidates_without_handler() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let (_product_id, chore_id, _exec_id) = make_abandoned_chore_with_workspace(&db, "late-pr-no-handler");

    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // Passing completion_handler = None; late-PR sweep should be skipped.
    // Also seed the in_review list so total > 0 and the sweep actually runs.
    let pr_url = "https://github.com/foo/bar/pull/78";
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    probe.set(pr_url, PrLifecycleState::Open(OpenPrStatus::clean()));

    let outcome = run_one_pass(
        db.as_ref(),
        probe.as_ref(),
        publisher.as_ref(),
        None,
        None, // no handler
        None,
    )
    .await;

    assert_eq!(
        outcome.late_pr_recovered, 0,
        "late_pr_recovered must be 0 when no handler is wired",
    );
}

/// Without a completion handler wired (tests / cold-path), the CI
/// retire path still fires but the worker-stop is a no-op — the
/// counter stays 0 and the execution is left untouched.
#[tokio::test]
async fn ci_resolved_without_handler_does_not_stop_worker() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let pr = "https://github.com/foo/bar/pull/899";
    let (_product_id, _chore, exec_id) = make_blocked_ci_chore_with_live_worker(&db, "C-898-nohandler", pr);

    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));

    let outcome = run_one_pass(
        db.as_ref(),
        probe.as_ref(),
        publisher.as_ref(),
        None,
        None, // no handler
        None,
    )
    .await;

    assert_eq!(outcome.ci_cleared, 1, "ci_failure still retires");
    assert_eq!(
        outcome.worker_stopped_on_review, 0,
        "no worker-stop without a handler, got: {outcome:?}",
    );
    // Execution untouched — still live.
    assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
}

// ----- parse_dequeue_event_nodes (merge-queue reason case) -----

/// Acceptance test for the CI-status invalidation gap: once a
/// failure is recorded (`ci_required_state = "fail"`, `blocked: ci_failure`),
/// a subsequent clean probe must propagate the recovery transition — the
/// `blocked_ci` re-poll set must re-check the PR and update the task's
/// `ci_required_state` to `"success"` so the kanban CI indicator clears.
#[tokio::test]
async fn ci_required_state_clears_when_rollup_recovers_to_success() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/702";
    let (product, chore) = make_chore_in_review(&db, "C-ci-state-clear", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // Pass 1: statusCheckRollup reports a FAILURE — simulates the initial
    // detection sweep that blocks the task.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-1")));
    let out1 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(out1.ci_flagged, 1, "first sweep must detect and block on CI failure");

    // ci_required_state should reflect the failing rollup after detection.
    let ci_state_after_fail = match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => t.ci_required_state,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(
        ci_state_after_fail.as_deref(),
        Some("fail"),
        "ci_required_state must be 'fail' once the failing rollup is recorded",
    );

    // Pass 2: statusCheckRollup flips to SUCCESS — simulates CI recovering
    // (developer fixed the issue or flaky test re-ran green). The
    // blocked_ci re-poll set must re-check this PR and propagate the
    // recovery, clearing both the block and the CI indicator.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-1")));
    let out2 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(out2.ci_cleared, 1, "clean probe must retire the ci_failure block");

    let t = match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(
        t.status,
        TaskStatus::InReview,
        "task must be back in_review after CI recovery"
    );
    assert!(t.blocked_reason.is_none(), "blocked_reason must be cleared");
    assert_eq!(
        t.ci_required_state.as_deref(),
        Some("success"),
        "ci_required_state must be 'success' after the rollup recovers — \
             this drives the PrCiIndicator green checkmark on the kanban card",
    );

    // A pr_poll_state_updated event must have been emitted so the macOS
    // kanban refreshes the CI indicator without waiting for a user action.
    let all_events = publisher.events.lock().await.clone();
    let has_poll_update = all_events
        .iter()
        .any(|(p, w, r)| p == &product && w == &chore && r == "pr_poll_state_updated");
    assert!(
        has_poll_update,
        "pr_poll_state_updated must be emitted when ci_required_state changes; \
             got: {all_events:?}",
    );
    // The poll rewrites only this task's CI / review columns: runtime-class.
    assert!(
        publisher
            .runtime_reasons()
            .await
            .contains(&"pr_poll_state_updated".to_owned()),
        "pr_poll_state_updated must be a runtime-class invalidation"
    );

    // The retire path emits a clear event; the poll-state safety net may
    // also re-emit `CiFailureCleared` (idempotent). Either way the macOS
    // "ci failing" chip must receive at least one clear signal.
    assert!(
        publisher.ci_failure_cleared_count(pr).await >= 1,
        "a CiFailureCleared event must reach the UI when CI recovers to success",
    );
}

/// Issue #1151: a stale "ci failing" badge keyed to an earlier head must
/// be cleared by the state poll even when the engine has no active
/// blocked signal / remediation attempt to retire. This is the leak the
/// blocked-signal retire path (`maybe_clear_blocked` → `on_ci_resolved`)
/// does not cover: the chore sits `in_review` with a persisted
/// `ci_required_state = "fail"` left over from a prior commit's failing
/// poll, no `task_blocked_signals` row armed, yet the macOS card still
/// shows the "ci failing" chip. When the current head polls green the poll
/// must broadcast `CiFailureCleared` so the chip reconciles away.
#[tokio::test]
async fn stale_ci_failing_badge_cleared_by_poll_without_active_signal() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1151";
    let (product, chore) = make_chore_in_review(&db, "C-stale-badge", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // Seed a stale failing poll-state directly — simulating the earlier
    // head's failing rollup having been recorded, while the engine's block
    // has since been quiesced (no active signal, status still in_review).
    let seeded = db
        .update_task_pr_poll_state(
            &chore,
            PrPollStateInput {
                ci_required_state: "fail",
                review_required_state: "unknown",
                ..Default::default()
            },
        )
        .unwrap();
    assert!(seeded.changed, "seed write must register a state change");
    assert!(
        db.active_blocked_signals(&chore).unwrap().is_empty(),
        "precondition: no active blocked signal — this is the uncovered leak path",
    );

    // Current head polls green.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-2")));
    let out = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    // No retire path fired (there was nothing blocked to retire) — proving
    // the clear came from the poll-state safety net, not `on_ci_resolved`.
    assert_eq!(
        out.ci_cleared, 0,
        "no blocked-signal retire should fire; the clear must come from the poll",
    );

    // The persisted CI state must now read success.
    let ci_state = match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => t.ci_required_state,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(ci_state.as_deref(), Some("success"));

    // And the UI must have received the badge-clearing event.
    assert_eq!(
        publisher.ci_failure_cleared_count(pr).await,
        1,
        "the poll must broadcast exactly one CiFailureCleared on fail → success",
    );

    // Sanity: the event carries the right product/work-item identifiers.
    let events = publisher.typed_events.lock().await.clone();
    assert!(
        events.iter().any(|(_, e)| matches!(
            e,
            boss_protocol::FrontendEvent::CiFailureCleared { product_id: p, work_item_id: w, pr_url: u, .. }
                if p == &product && w == &chore && u == pr
        )),
        "CiFailureCleared must carry the chore's product/work-item/pr ids; got: {events:?}",
    );
}

/// `ci_flaky_retriggered` had no arm in `maybe_clear_blocked`'s dispatch: it
/// fell through to the `other =>` debug arm, which owns nothing and clears
/// nothing. When it was the ONLY active signal — a worker classified a
/// failure as infra, re-ran the build, and pushed nothing — no retire path
/// ever dispatched, so the flake tag stayed armed on the card after CI went
/// green. It rides alongside `ci_failure` in the common case, which is the
/// only reason the omission was survivable at all.
///
/// It belongs on the same axis as `ci_failure`: `ci_watch::on_ci_resolved` is
/// its retire path too, and the clear-side SQL
/// (`clear_ci_failure_signal_only`) already listed the reason.
#[tokio::test]
async fn a_lone_ci_flaky_retriggered_signal_is_cleared_when_ci_goes_green() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1153";
    let (product, chore) = make_chore_in_review(&db, "C-lone-flaky", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // A worker took the flake/infra exit on an ordinary per-PR CI failure:
    // the attempt goes terminal `retriggered` and stamps the signal.
    let attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.to_owned(),
            pr_number: 1153,
            head_branch: "feature".to_owned(),
            head_sha_at_trigger: "head-1".to_owned(),
            attempt_kind: "retrigger".to_owned(),
            consumes_budget: 0,
            failed_checks: "[]".to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("fresh attempt row");
    db.mark_ci_remediation_retriggered(&attempt.id)
        .unwrap()
        .expect("attempt flips to retriggered");

    let signals = db.active_blocked_signals(&chore).unwrap();
    assert_eq!(
        signals.iter().map(|s| s.reason.as_str()).collect::<Vec<_>>(),
        vec!["ci_flaky_retriggered"],
        "precondition: this is the ONLY active signal — the uncovered dispatch case",
    );

    // The re-run comes back green.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-1")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    assert!(
        db.active_blocked_signals(&chore).unwrap().is_empty(),
        "a green re-run must retire the flake signal, not leave it armed forever: {:?}",
        db.active_blocked_signals(&chore).unwrap(),
    );
}

/// The poll-state safety net must NOT fire on a no-op clean poll: a chore
/// whose CI was already `success` (or never failing) must not emit a
/// spurious `CiFailureCleared` on every sweep. Only a genuine
/// `fail → success` transition clears the badge.
#[tokio::test]
async fn clean_poll_without_prior_failure_does_not_emit_clear() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1152";
    let (_product, _chore) = make_chore_in_review(&db, "C-no-spurious-clear", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-1")));
    // Two sweeps: the first writes success (prior NULL), the second is a
    // confirmed no-op. Neither saw a prior "fail" so neither may clear.
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    assert_eq!(
        publisher.ci_failure_cleared_count(pr).await,
        0,
        "a clean poll with no prior failing state must not emit CiFailureCleared",
    );
}

/// When a task is `blocked: ci_failure` at the time its PR is merged, any
/// pending `ci_remediations` rows must be abandoned so the macOS kanban
/// clears the "ci failing" badge. Without this cleanup the pending row
/// causes the badge to reappear on every `sendListCiRemediations` call
/// (a real repro path from the CI-status invalidation gap).
#[tokio::test]
async fn merge_of_ci_blocked_pr_clears_badge() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/703";
    let (_product, chore) = make_chore_in_review(&db, "C-merge-clears-badge", pr);
    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // Pass 1: CI fails — chore flips to blocked: ci_failure with a pending
    // ci_remediations row.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-1")));
    let out1 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(out1.ci_flagged, 1);
    // Unified in_review model: the parent stays in_review with a CI-fix
    // revision in flight; the pending ci_remediations row still exists and
    // is what drives the badge this test guards.
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::InReview),
        other => panic!("expected chore, got {other:?}"),
    }

    // Verify the pending ci_remediations row exists (its presence is what
    // drives the badge via sendListCiRemediations).
    let active = db.active_ci_remediation_for_work_item(&chore).unwrap();
    assert!(
        active.is_some(),
        "a pending ci_remediations row must exist after detection"
    );

    // Pass 2: GitHub reports the PR as MERGED while CI is still failing on
    // the head branch (force-merge / merge-queue scenario). The sweep must
    // mark the pending row abandoned so it no longer shows up as
    // pending/running in the remediations list.
    probe.states.lock().unwrap().insert(
        pr.to_owned(),
        Ok(PrLifecycleProbe::builder()
            .url(pr.to_owned())
            .state(PrLifecycleState::Merged)
            .labels(vec![])
            .review(PrReviewState::Unknown)
            .build()),
    );
    let out2 = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(out2.merged, 1, "merge must be detected");

    // Task must be done.
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }

    // The pending ci_remediations row must now be abandoned — a pending
    // row here would cause sendListCiRemediations to re-set the "ci
    // failing" badge on every app restart even though the task is done.
    let still_active = db.active_ci_remediation_for_work_item(&chore).unwrap();
    assert!(
        still_active.is_none(),
        "pending ci_remediations row must be abandoned on PR merge; \
             badge would persist on app restart otherwise",
    );
}

// NOTE: PR-number parsing behavior (standard URL, query/fragment stripping,
// trailing-path tolerance, and the strict rejections) is covered by the
// canonical parser's tests in `boss_github::pr_url`. `stored_pr_number` here
// is a thin `i64` adaptor over that helper for durable-row storage.
#[test]
fn stored_pr_number_adapts_to_i64() {
    assert_eq!(stored_pr_number("https://github.com/o/r/pull/123"), Some(123));
    assert_eq!(stored_pr_number("not a url at all"), None);
}

#[test]
fn ci_state_str_maps_each_variant() {
    assert_eq!(ci_state_str(&OpenPrCiStatus::Clean), "success");
    assert_eq!(ci_state_str(&OpenPrCiStatus::InFlight), "in_progress");
    assert_eq!(ci_state_str(&OpenPrCiStatus::Failing { failures: vec![] }), "fail",);
}

#[test]
fn ci_detail_json_serializes_failing_checks() {
    let ci = OpenPrCiStatus::Failing {
        failures: vec![failure("ci/test", "FAILURE"), failure("ci/lint", "TIMED_OUT")],
    };
    let json = ci_detail_json(&ci).expect("non-empty failures → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!([
            {"name": "ci/test", "conclusion": "FAILURE"},
            {"name": "ci/lint", "conclusion": "TIMED_OUT"},
        ]),
    );
}

#[test]
fn ci_detail_json_none_when_failures_empty() {
    // Empty failure list → None so the DB column is NULL, not "[]".
    let ci = OpenPrCiStatus::Failing { failures: vec![] };
    assert_eq!(ci_detail_json(&ci), None);
}

#[test]
fn ci_detail_json_none_for_non_failing_variants() {
    assert_eq!(ci_detail_json(&OpenPrCiStatus::Clean), None);
    assert_eq!(ci_detail_json(&OpenPrCiStatus::InFlight), None);
}

#[test]
fn poll_ci_detail_serializes_in_flight_check_names() {
    let json = poll_ci_detail(&OpenPrCiStatus::InFlight, &["bazel-build-test".into(), "lint".into()])
        .expect("named in-flight checks → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!([{ "name": "bazel-build-test" }, { "name": "lint" }]),
    );
}

#[test]
fn poll_ci_detail_in_flight_empty_names_is_none() {
    assert_eq!(poll_ci_detail(&OpenPrCiStatus::InFlight, &[]), None);
    assert_eq!(poll_ci_detail(&OpenPrCiStatus::InFlight, &["  ".into()]), None);
}

#[test]
fn poll_ci_detail_failing_ignores_outstanding_names() {
    let ci = OpenPrCiStatus::Failing {
        failures: vec![failure("ci/test", "FAILURE")],
    };
    let json = poll_ci_detail(&ci, &["still-running".into()]).expect("failing list wins");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!([{ "name": "ci/test", "conclusion": "FAILURE" }]),
    );
}

#[test]
fn review_detail_json_none_when_empty() {
    assert_eq!(review_detail_json(&[]), None);
}

#[test]
fn review_detail_json_serializes_logins() {
    let reviewers = vec!["alice".to_owned(), "bob".to_owned()];
    let json = review_detail_json(&reviewers).expect("non-empty → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed, serde_json::json!(["alice", "bob"]));
}

#[tokio::test]
async fn merge_into_parent_branch_preserves_dependency_hold() {
    for (base, default) in [("feature/parent", "main"), ("main", "trunk"), ("", "main")] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/42";
        let (product, parent) = make_chore_in_review(&db, "prerequisite", pr);
        let dependent = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(product)
                    .name("dependent")
                    .depends_on(vec![parent.clone()])
                    .build(),
            )
            .unwrap();
        assert_eq!(dependent.status, TaskStatus::Blocked);
        let observed = crate::probe::parse_probe_json(
            pr,
            &serde_json::json!({
                "state":"MERGED", "mergedAt":"2026-11-17T00:30:00Z",
                "baseRefName":base, "defaultBranch":default,
            })
            .to_string(),
            None,
        )
        .unwrap();
        assert!(observed.base_branch_error.is_some());
        let probe = StubProbe::new();
        probe.states.lock().unwrap().insert(pr.into(), Ok(observed));
        let publisher = RecordingPublisher::default();
        for _ in 0..2 {
            let result = run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
            assert_eq!(result.merged, 0);
        }
        let events = publisher.events.lock().await;
        let refusals = events
            .iter()
            .filter(|(_, _, reason)| reason == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED)
            .count();
        assert_eq!(refusals, 1, "unchanged refusal publishes once");
        drop(events);
        assert!(db.get_merge_evidence(&parent).unwrap().is_none());
        let WorkItem::Chore(task) = db.get_work_item(&parent).unwrap() else {
            panic!("expected chore")
        };
        assert_eq!(task.status, TaskStatus::InReview);
        assert!(!db.try_unblock_dependency_if_resolved(&dependent.id).unwrap());
        let WorkItem::Chore(task) = db.get_work_item(&dependent.id).unwrap() else {
            panic!("expected dependent")
        };
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
        assert_eq!(db.gating_prereqs_for(&dependent.id).unwrap(), vec![parent.clone()]);
        let attentions = db.list_attention_items_for_work_item(&parent).unwrap();
        let refusals: Vec<_> = attentions
            .iter()
            .filter(|a| a.kind == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED)
            .collect();
        assert_eq!(refusals.len(), 1, "repeated polling deduplicates the attention");
        assert!(refusals[0].body_markdown.contains(base));

        // A separate observation proving delivery to the actual default can release the hold.
        let landed = crate::probe::parse_probe_json(
            pr,
            &serde_json::json!({
                "state":"MERGED", "baseRefName":default, "defaultBranch":default,
            })
            .to_string(),
            None,
        )
        .unwrap();
        probe.states.lock().unwrap().insert(pr.into(), Ok(landed));
        assert_eq!(
            run_one_pass(&db, probe.as_ref(), &publisher, None, None, None)
                .await
                .merged,
            1
        );
        assert!(db.gating_prereqs_for(&dependent.id).unwrap().is_empty());
    }
}

#[test]
fn batched_probe_preserves_default_branch_validation() {
    assert!(crate::probe::PR_PROBE_FIELDS.contains("repository { defaultBranchRef { name } }"));
    for base in ["trunk", "feature/parent"] {
        let flat = crate::probe::flatten_batched_pr_node(&serde_json::json!({
            "state":"MERGED", "baseRefName":base,
            "repository":{"defaultBranchRef":{"name":"trunk"}},
        }));
        let probe =
            crate::probe::parse_probe_json("https://github.com/foo/bar/pull/42", &flat.to_string(), None).unwrap();
        assert_eq!(probe.base_branch_error.is_none(), base == "trunk");
    }
}

#[tokio::test]
async fn successful_probe_preserves_base_refusal_about_another_pr() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/42";
    let (_, chore) = make_chore_in_review(&db, "binding repair", pr);
    let kind = boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED;
    db.upsert_work_item_attention(
        &chore,
        kind,
        "Wrong base",
        "https://github.com/foo/bar/pull/99: refused feature/parent",
    )
    .unwrap();
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;
    assert!(
        db.list_attention_items_for_work_item(&chore)
            .unwrap()
            .iter()
            .any(|item| item.kind == kind && item.status == "open")
    );
}

#[tokio::test]
async fn refused_open_base_still_refreshes_poll_state() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/42";
    let (_, chore) = make_chore_in_review(&db, "unsupported base", pr);
    let observed = crate::probe::parse_probe_json(
        pr,
        &serde_json::json!({
            "state": "OPEN", "baseRefName": "feature/parent", "defaultBranch": "main",
        })
        .to_string(),
        None,
    )
    .unwrap();
    let probe = StubProbe::new();
    probe.states.lock().unwrap().insert(pr.into(), Ok(observed));
    let publisher = RecordingPublisher::default();
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    let WorkItem::Chore(task) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore")
    };
    assert!(task.ci_required_state.is_some());

    // A CI transition on the same refused PR must not re-raise the attention.
    {
        let mut states = probe.states.lock().unwrap();
        let Some(Ok(entry)) = states.get_mut(pr) else {
            panic!("probe entry")
        };
        entry.state = PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![]));
    }
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    let refusals = publisher
        .events
        .lock()
        .await
        .iter()
        .filter(|(_, _, reason)| reason == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED)
        .count();
    assert_eq!(refusals, 1, "CI changes do not republish an unchanged refusal");
    let body = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .find(|a| a.kind == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED)
        .unwrap()
        .body_markdown;
    assert!(
        body.contains("was observed as open with base `feature/parent`"),
        "{body}"
    );
}

fn parent_base_probe(pr: &str, state: &str) -> PrLifecycleProbe {
    crate::probe::parse_probe_json(
        pr,
        &serde_json::json!({
            "state": state, "baseRefName": "feature/parent", "defaultBranch": "main",
        })
        .to_string(),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn mark_merged_refuses_a_merge_into_a_non_default_branch() {
    // Every merge-completion caller (the sweep and the pending-disarm drain)
    // shares this chokepoint.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/42";
    let (product, parent) = make_chore_in_review(&db, "prerequisite", pr);
    let dependent = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.clone())
                .name("dependent")
                .depends_on(vec![parent.clone()])
                .build(),
        )
        .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: parent.clone(),
        product_id: product,
        pr_url: pr.to_owned(),
    };
    let probe = parent_base_probe(pr, "MERGED");
    let publisher = RecordingPublisher::default();
    assert!(!crate::sweep::mark_merged(&db, &publisher, None, &candidate, &probe).await);
    assert!(db.get_merge_evidence(&parent).unwrap().is_none());
    let WorkItem::Chore(task) = db.get_work_item(&parent).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    let WorkItem::Chore(task) = db.get_work_item(&dependent.id).unwrap() else {
        panic!("expected dependent")
    };
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert!(
        db.list_attention_items_for_work_item(&parent)
            .unwrap()
            .iter()
            .any(|a| a.kind == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED)
    );
}

#[tokio::test]
async fn pending_disarm_drain_refuses_a_merge_into_a_non_default_branch() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/42";
    let (product, parent) = make_chore_in_review(&db, "prerequisite", pr);
    let dependent = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.clone())
                .name("dependent")
                .depends_on(vec![parent.clone()])
                .build(),
        )
        .unwrap();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(&parent)
            .pr_url(pr)
            .head_sha("before-disarm")
            .build(),
        "{}",
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE github_merge_intents SET status = 'disarm_pending' WHERE work_item_id = ?1",
            [&parent],
        )
        .unwrap();
    assert!(db.merge_disarm_pending(&parent, pr).unwrap());
    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.into(), Ok(parent_base_probe(pr, "MERGED")));
    let publisher = RecordingPublisher::default();
    let host = NoopSweepHost::default();
    crate::disarm_drain::drain_pending_merge_disarms(&db, probe.as_ref(), &publisher, &host).await;
    assert_eq!(host.disarms.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!db.merge_disarm_pending(&parent, pr).unwrap());
    assert!(db.list_pending_merge_disarms().unwrap().is_empty());
    assert!(db.get_merge_evidence(&parent).unwrap().is_none());
    let WorkItem::Chore(task) = db.get_work_item(&parent).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::InReview);
    let WorkItem::Chore(task) = db.get_work_item(&dependent.id).unwrap() else {
        panic!("expected dependent")
    };
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
    assert!(
        db.list_attention_items_for_work_item(&parent)
            .unwrap()
            .iter()
            .any(|a| a.kind == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED)
    );
}

fn mark_disarm_pending(db: &WorkDb, work_item_id: &str, pr: &str) {
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(work_item_id)
            .pr_url(pr)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE github_merge_intents SET status = 'disarm_pending' WHERE work_item_id = ?1",
            [work_item_id],
        )
        .unwrap();
}

#[tokio::test]
async fn pending_disarm_drain_skips_a_cooling_pr_and_still_withdraws_another() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let cooling_pr = "https://github.com/foo/bar/pull/1";
    let ready_pr = "https://github.com/foo/bar/pull/2";
    let (_, cooling) = make_chore_in_review(&db, "cooling", cooling_pr);
    let (_, ready) = make_chore_in_review(&db, "ready", ready_pr);
    mark_disarm_pending(&db, &cooling, cooling_pr);
    mark_disarm_pending(&db, &ready, ready_pr);
    crate::mutation_guard::note_merge_disarm_failure(&cooling);
    let probe = StubProbe::new();
    let publisher = RecordingPublisher::default();
    let host = NoopSweepHost::default();
    crate::disarm_drain::drain_pending_merge_disarms(&db, probe.as_ref(), &publisher, &host).await;
    assert_eq!(host.disarms.load(std::sync::atomic::Ordering::SeqCst), 1);
    crate::mutation_guard::clear_merge_disarm_backoff(&cooling);
}

#[tokio::test]
async fn pending_disarm_drain_skips_probe_when_every_disarm_is_cooling() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let cooling_pr = "https://github.com/foo/bar/pull/10";
    let (_, cooling) = make_chore_in_review(&db, "cooling-only", cooling_pr);
    mark_disarm_pending(&db, &cooling, cooling_pr);
    crate::mutation_guard::note_merge_disarm_failure(&cooling);
    let probe = StubProbe::new();
    let publisher = RecordingPublisher::default();
    let host = NoopSweepHost::default();
    crate::disarm_drain::drain_pending_merge_disarms(&db, probe.as_ref(), &publisher, &host).await;
    assert!(probe.calls.lock().unwrap().is_empty());
    assert_eq!(host.disarms.load(std::sync::atomic::Ordering::SeqCst), 0);
    crate::mutation_guard::clear_merge_disarm_backoff(&cooling);
}

#[tokio::test]
async fn pending_disarm_drain_stands_down_engine_wide_after_rate_limit() {
    crate::mutation_guard::with_isolated_merge_disarm_cooldown(async {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let limited_pr = "https://github.com/foo/bar/pull/11";
        let ready_pr = "https://github.com/foo/bar/pull/12";
        let (_, limited) = make_chore_in_review(&db, "limited", limited_pr);
        let (_, ready) = make_chore_in_review(&db, "ready", ready_pr);
        mark_disarm_pending(&db, &limited, limited_pr);
        mark_disarm_pending(&db, &ready, ready_pr);
        crate::mutation_guard::note_merge_disarm_unanswered(&limited);
        let probe = StubProbe::new();
        let publisher = RecordingPublisher::default();
        let host = NoopSweepHost::default();
        crate::disarm_drain::drain_pending_merge_disarms(&db, probe.as_ref(), &publisher, &host).await;
        assert!(probe.calls.lock().unwrap().is_empty());
        assert_eq!(host.disarms.load(std::sync::atomic::Ordering::SeqCst), 0);
        crate::mutation_guard::clear_merge_disarm_backoff(&limited);
    })
    .await;
}

#[tokio::test]
async fn closed_unmerged_pr_on_a_non_default_base_still_retires() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/42";
    let (_, chore) = make_chore_in_review(&db, "closed stacked", pr);
    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.into(), Ok(parent_base_probe(pr, "OPEN")));
    let publisher = RecordingPublisher::default();
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    assert!(
        db.list_attention_items_for_work_item(&chore)
            .unwrap()
            .iter()
            .any(|a| a.kind == boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED && a.status == "open"),
        "an open stacked PR must raise a base refusal before it closes"
    );
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.into(), Ok(parent_base_probe(pr, "CLOSED")));
    let outcome = run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    assert_eq!(outcome.closed_unmerged, 1);
    let WorkItem::Chore(task) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::Done);
    assert!(
        db.list_attention_items_for_work_item(&chore)
            .unwrap()
            .iter()
            .all(|a| a.kind != boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED || a.status != "open"),
        "retiring a closed-unmerged PR must resolve its open base refusal"
    );
}

#[tokio::test]
async fn queue_rebounce_override_does_not_stamp_synthetic_fail_on_green_repair_head() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2651";
    let (product_id, chore) = make_chore_in_review(&db, "C-queue-override-ci-outcome", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "original-pr-head",
            "synthetic-queue-commit",
            None,
            &[RequiredCheckFailure {
                job_key: None,
                name: "ci/test".to_owned(),
                conclusion: "FAILURE".to_owned(),
                target_url: "https://buildkite.com/foo/bar/builds/1".to_owned(),
                provider: CiProvider::Buildkite,
                provider_job_id: Some("job-1".to_owned()),
            }],
        )
        .await
    );
    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("active merge_queue_rebounce attempt");
    db.record_ci_repair_push(
        crate::work::CiRepairPush::builder()
            .attempt_id(attempt.id.clone())
            .work_item_id(chore.clone())
            .attempt_kind(attempt.attempt_kind.clone())
            .original_head("original-pr-head")
            .repair_head("repaired-pr-head")
            .build(),
    )
    .unwrap();

    // Poll while the merge_queue_rebounce attempt is still active, with the
    // PR-head rollup green on `repaired-pr-head`. `update_pr_poll_state` keeps
    // the task's displayed `ci_required_state` as "fail" for the queue failure,
    // but `ci_repair_outcomes` must record the raw PR-head rollup ("success"),
    // never the synthetic "fail".
    let mut probe = crate::probe::parse_probe_json(
        pr,
        &serde_json::json!({
            "state": "OPEN",
            "baseRefName": "main",
            "defaultBranch": "main",
            "headRefOid": "repaired-pr-head",
        })
        .to_string(),
        None,
    )
    .unwrap();
    probe.state = PrLifecycleState::Open(OpenPrStatus {
        mergeability: OpenPrMergeability::Clean,
        ci: OpenPrCiStatus::Clean,
    });
    crate::sweep::update_pr_poll_state(&db, publisher.as_ref(), &candidate, &probe, None, "test").await;

    let WorkItem::Chore(task) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.ci_required_state.as_deref(), Some("fail"));

    let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
    assert_eq!(
        outcome.ci_result,
        Some(crate::work::CiRepairCiResult::Success),
        "raw green PR-head rollup must not be overwritten by the synthetic queue-rebounce fail override"
    );
}

/// A worker can push a repair head, have that head observed green, and have
/// the PR merge (cancelling the live revision) before it declares completion.
/// The repair attempt and its first CI result must remain queryable.
#[tokio::test]
async fn merged_sweep_after_green_observation_keeps_ci_repair_outcome_through_cancellation() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/4126";
    let (product, chore) = make_chore_in_review(&db, "repair-merge-cancel", pr);

    let attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product,
            work_item_id: chore.clone(),
            pr_url: pr.to_owned(),
            pr_number: 4126,
            head_branch: "feature".into(),
            head_sha_at_trigger: "orig".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let revision = db
        .create_revision(
            crate::work::CreateRevisionInput::builder()
                .parent_task_id(&chore)
                .name("fix-ci")
                .description("fix CI")
                .created_via(format!("ci-fix:{}", attempt.id))
                .build(),
            &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();

    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:foo/bar.git")
                .build(),
        )
        .unwrap();
    let (exec, run) = db
        .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/workspaces/ws-1")
        .unwrap();
    finish_run_worker_pane_alive(&db, &exec.id, &run.id, Some("Spawned worker pane in slot 1."));
    db.set_execution_pr_head_before(&exec.id, "orig").unwrap();
    db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
        .unwrap();

    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "repair")));
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = RecordingCompletionHandler::default();

    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert!(db.ci_repair_outcome(&attempt.id).unwrap().is_none());
    db.set_revision_stop_contributed_head(&exec.id, "repair").unwrap();

    probe.set(pr, PrLifecycleState::Merged);
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, Some(&handler), None).await;
    assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Cancelled);

    let later = db
        .record_worker_pr_completion(
            &exec.id,
            pr,
            Some("repair"),
            None,
            crate::work::WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap();
    assert!(later.is_none(), "cancelled execution cannot re-complete");

    let kept = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
    assert_eq!(kept.repair_head.as_deref(), Some("repair"));
    assert_eq!(kept.ci_result, Some(crate::work::CiRepairCiResult::Success));
    let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
    let row = totals.get(&chore).unwrap();
    assert_eq!(row.countable, 1);
    assert_eq!(row.next_ci_green, 1);
}

#[tokio::test]
async fn ci_budget_exhausted_merge_block_stays_when_later_head_fails_and_clears_when_later_head_passes() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    let pr = "https://github.com/foo/bar/pull/4299";
    let (_product, chore) = make_chore_in_review(&db, "C-budget-head-green", pr);

    db.record_merge_intent(&chore, pr, Some("head-1")).unwrap();
    for _ in 0..3 {
        db.increment_ci_attempts_used(&chore).unwrap();
    }

    let probe = StubProbe::new();
    let publisher = Arc::new(RecordingPublisher::default());

    // 1. head-1 fails checks with budget spent -> merge_blocking_state is merge_blocked.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-1")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    let WorkItem::Chore(after_head1) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(
        after_head1.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );
    assert_eq!(
        after_head1
            .merge_blocking_state
            .as_ref()
            .map(|s| s.status_line.as_str()),
        Some(boss_protocol::MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED)
    );

    // 2. Human-filed revision pushes head-2; while checks are in_progress, old head-1 block clears.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_in_flight(pr, "head-2")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    let WorkItem::Chore(head2_inflight) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(head2_inflight.status, TaskStatus::InReview);
    assert_eq!(head2_inflight.merge_blocking_state, None);
    assert_eq!(head2_inflight.merge_intent, None);

    // 3. head-2 fails required checks -> budget is still spent, so the block stays on head-2.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-2")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    let WorkItem::Chore(head2_failed) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(
        head2_failed.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );
    assert_eq!(
        head2_failed
            .merge_intent
            .as_ref()
            .and_then(|i| i.decided_head_sha.as_deref()),
        Some("head-2")
    );

    // 4. Another revision pushes head-3; checks run (in_progress) and then pass (Clean).
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_in_flight(pr, "head-3")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-3")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let WorkItem::Chore(head3_clean) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(head3_clean.status, TaskStatus::InReview);
    assert_eq!(head3_clean.ci_required_state.as_deref(), Some("success"));
    assert_eq!(
        head3_clean.merge_blocking_state, None,
        "stale CI-fix-budget-spent merge block must clear once head-3 required checks pass"
    );
    assert_eq!(head3_clean.merge_intent, None);
}

#[tokio::test]
async fn queue_budget_exhaustion_preserves_queue_provenance_across_same_head_clean_poll_and_retirement() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    let pr = "https://github.com/foo/bar/pull/4351";
    let (product, chore) = make_chore_in_review(&db, "C-queue-budget-clean-poll", pr);

    db.record_merge_intent(&chore, pr, Some("head-q")).unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    db.note_merge_intent_left_queue_at_head(&chore, pr, "failed_checks", now, Some("head-q"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-q' WHERE id = ?1", [&chore])
        .unwrap();
    for _ in 0..3 {
        db.increment_ci_attempts_used(&chore).unwrap();
    }

    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id: product.clone(),
        pr_url: pr.to_owned(),
    };

    // 1. Production queue-side failure path hits budget exhaustion first.
    let handled = crate::ci_watch::on_merge_queue_rebounce_detected(
        &db,
        crate::queue_ci_contract::test_context(publisher.as_ref()),
        &candidate,
        "head-q",
        "synthetic-q",
        None,
        &[],
    )
    .await;
    assert!(
        handled,
        "queue budget exhaustion should flip the task and end the intent"
    );
    assert!(db.active_merge_intent(&chore, pr).unwrap().is_none());

    let (stored_reason, stored_head, stored_on_card): (Option<String>, Option<String>, i64) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT reason, decided_head_sha, on_card FROM merge_intents WHERE work_item_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [&chore],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        stored_reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED)
    );
    assert_eq!(stored_head.as_deref(), Some("head-q"));
    assert_eq!(stored_on_card, 1);

    // 2. Subsequent clean PR-branch poll on the SAME head runs both
    //    `update_pr_poll_state` and `ci_watch::on_ci_resolved` (signal
    //    retirement). Neither may clear the unresolved same-head queue pause.
    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-q")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let on_card_after_poll: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT on_card FROM merge_intents WHERE work_item_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [&chore],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        on_card_after_poll, 1,
        "clean same-head branch poll and retirement must keep queue_ci_budget_exhausted on the card"
    );
    let WorkItem::Chore(after_clean_same_head) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(
        after_clean_same_head
            .merge_intent
            .as_ref()
            .and_then(|i| i.reason.as_deref()),
        Some(boss_protocol::MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED)
    );
    assert_eq!(
        after_clean_same_head
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );

    // Direct signal retirement on the same head must also preserve `on_card`.
    db.clear_resolved_pr_signal(&chore, pr, true).unwrap();
    let on_card_after_direct_retire: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT on_card FROM merge_intents WHERE work_item_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [&chore],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(on_card_after_direct_retire, 1);

    // 3. Pushing a new head whose required checks pass clears the stale queue pause.
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_clean(pr, "head-next")));
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let WorkItem::Chore(after_new_head) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(after_new_head.merge_intent, None);
    assert_eq!(after_new_head.merge_blocking_state, None);
}
