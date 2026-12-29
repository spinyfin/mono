//! A PR delivered ahead of its CI is polled like one in review, and a failure
//! goes through the usual CI watch without releasing the hold.

use boss_protocol::TaskStatus;
use boss_work_db::CiContinuationState;

use super::*;

const PR: &str = "https://github.com/foo/bar/pull/900";

#[tokio::test]
async fn a_held_card_gets_one_ci_fix_and_stays_held() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    let probe = StubProbe::new();
    probe.set_probe(PR, probe_ci_failing(PR, "head-1"));
    let publisher = RecordingPublisher::default();

    for _ in 0..2 {
        run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    }

    assert!(probe.call_count(PR) > 0);
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
    assert_eq!(db.list_ci_remediations(None, &[], Some(&chore), None).unwrap().len(), 1);
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected a task");
    };
    assert_eq!(task.status, TaskStatus::Active);
    assert_eq!(db.ci_continuation(PR).unwrap().unwrap().accepted_head, "head-1");
    assert_ne!(
        db.ci_continuation(PR).unwrap().unwrap().state,
        CiContinuationState::Satisfied
    );
}

#[tokio::test]
async fn a_held_delivering_revision_does_not_block_a_follow_up_ci_fix() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-rev", PR);
    // Initial delivery holds the root card.
    hold_for_ci(&db, &chore, PR, "head-1");

    // A CI-fix revision delivers head-2 ahead of CI and stays `active` (PendingReview).
    let product_id = match db.get_work_item(&chore).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.product_id,
        other => panic!("expected task: {other:?}"),
    };
    let rev_id = "task_rev_ci_fix_1".to_owned();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, parent_task_id, kind, name, status, priority, created_via, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'revision', 'ci-fix-1', 'active', 'medium', 'ci-fix:1', '1', '1')",
            rusqlite::params![rev_id, product_id, chore],
        )
        .unwrap();
    let attempt = db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id,
            work_item_id: chore.clone(),
            pr_url: PR.to_owned(),
            pr_number: 900,
            head_branch: "branch".to_owned(),
            head_sha_at_trigger: "head-1".to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: "[]".to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: Some("head-1".to_owned()),
        })
        .unwrap()
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &rev_id).unwrap();
    let rev_exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.record_worker_pr_completion_with_extras(
        &rev_exec.id,
        PR,
        boss_work_db::WorkerPrCompletionTarget::PendingReview,
        boss_work_db::WorkerPrCompletionExtras::builder()
            .pr_head_after("head-2")
            .build(),
    )
    .unwrap()
    .unwrap();
    assert!(!db.has_in_flight_ci_fix_revision(&chore).unwrap());
    assert!(db.is_delivered_ci_continuation_revision(&rev_id).unwrap());

    // head-2 fails CI: exactly one new, dispatchable fix run must be created without being gated on `rev`.
    let probe = StubProbe::new();
    probe.set_probe(PR, probe_ci_failing(PR, "head-2"));
    let publisher = RecordingPublisher::default();
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;

    let remediations = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert_eq!(remediations.len(), 2, "expected follow-up fix for head-2");
    let new_rev_id = remediations
        .iter()
        .find(|r| r.head_sha_at_trigger == "head-2")
        .and_then(|r| r.revision_task_id.as_deref())
        .expect("new fix revision for head-2");
    assert_ne!(new_rev_id, rev_id);
    assert!(
        db.list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: new_rev_id.to_owned(),
            direction: None,
        })
        .unwrap()
        .prerequisites
        .iter()
        .all(|d| d.prerequisite_id != rev_id),
        "new fix revision must not be blocked behind the held delivering revision"
    );

    // Deliver the second CI-fix revision (`head-3`) while `rev_id` is still held `active`.
    let rev2_exec_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM work_executions WHERE work_item_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [new_rev_id],
            |r| r.get(0),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [new_rev_id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [rev2_exec_id.as_str()],
        )
        .unwrap();
    db.record_worker_pr_completion_with_extras(
        &rev2_exec_id,
        PR,
        boss_work_db::WorkerPrCompletionTarget::PendingReview,
        boss_work_db::WorkerPrCompletionExtras::builder()
            .pr_head_after("head-3")
            .build(),
    )
    .unwrap()
    .unwrap();
    // Both the superseded revision (`rev_id`) and the latest (`new_rev_id`) remain exempt.
    assert!(db.is_delivered_ci_continuation_revision(&rev_id).unwrap());
    assert!(db.is_delivered_ci_continuation_revision(new_rev_id).unwrap());
    assert!(!db.has_in_flight_ci_fix_revision(&chore).unwrap());

    // head-3 fails CI: a third dispatchable fix must be created and not gated on rev1 or rev2.
    probe.set_probe(PR, probe_ci_failing(PR, "head-3"));
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    let remediations = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert_eq!(remediations.len(), 3, "expected third fix for head-3");
    let third_rev_id = remediations
        .iter()
        .find(|r| r.head_sha_at_trigger == "head-3")
        .and_then(|r| r.revision_task_id.as_deref())
        .expect("third fix revision for head-3");
    assert_ne!(third_rev_id, rev_id);
    assert_ne!(third_rev_id, new_rev_id);
    let third_prereqs = db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: third_rev_id.to_owned(),
            direction: None,
        })
        .unwrap()
        .prerequisites;
    assert!(
        third_prereqs
            .iter()
            .all(|d| d.prerequisite_id != rev_id && d.prerequisite_id != new_rev_id),
        "third fix revision must not be blocked behind earlier held revisions"
    );

    // Cancel the unstarted third fix so passing CI can release the continuation.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [third_rev_id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'cancelled' WHERE work_item_id = ?1",
            [third_rev_id],
        )
        .unwrap();
    // Simulate a pass on head-3 and finish the continuation: neither rev1 nor rev2 stays active.
    let satisfied = db.satisfy_ci_continuation(PR, "head-3").unwrap().unwrap();
    assert_eq!(satisfied.state, CiContinuationState::Satisfied);
    db.finish_ci_continuation(PR).unwrap();
    db.release_review_hold(new_rev_id, None).unwrap();
    for id in [&rev_id, &new_rev_id.to_owned()] {
        let (WorkItem::Task(t) | WorkItem::Chore(t)) = db.get_work_item(id).unwrap() else {
            panic!("expected task {id}");
        };
        assert!(t.deleted_at.is_none(), "revision {id} must not be archived");
        assert_eq!(t.status, TaskStatus::InReview, "revision {id} must reach in_review");
    }
}

#[tokio::test]
async fn a_delivered_held_ci_fix_revision_survives_in_flight_and_green_probes() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-fix-survives", PR);
    hold_for_ci(&db, &chore, PR, "head-1");

    let product_id = match db.get_work_item(&chore).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.product_id,
        other => panic!("expected task: {other:?}"),
    };
    let rev_id = "task_rev_ci_fix_survive".to_owned();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, parent_task_id, kind, name, status, priority, created_via, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'revision', 'ci-fix-survive', 'active', 'medium', 'ci-fix:survive', '1', '1')",
            rusqlite::params![rev_id, product_id, chore],
        )
        .unwrap();
    let attempt = db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id,
            work_item_id: chore.clone(),
            pr_url: PR.to_owned(),
            pr_number: 900,
            head_branch: "branch".to_owned(),
            head_sha_at_trigger: "head-1".to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: "[]".to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: Some("head-1".to_owned()),
        })
        .unwrap()
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &rev_id).unwrap();
    let rev_exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.record_worker_pr_completion_with_extras(
        &rev_exec.id,
        PR,
        boss_work_db::WorkerPrCompletionTarget::PendingReview,
        boss_work_db::WorkerPrCompletionExtras::builder()
            .pr_head_after("head-2")
            .build(),
    )
    .unwrap()
    .unwrap();
    assert!(db.is_delivered_ci_continuation_revision(&rev_id).unwrap());

    // First probe sees head-2 InFlight: ci_watch abandons the stale head-1 attempt
    // and tries to close its revision as moot. The held delivered revision must survive.
    let probe = StubProbe::new();
    probe.set_probe(PR, probe_ci_in_flight(PR, "head-2"));
    let publisher = RecordingPublisher::default();
    let host = ReconcileContinuationHost;
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;

    let (WorkItem::Task(rev_after_inflight) | WorkItem::Chore(rev_after_inflight)) = db.get_work_item(&rev_id).unwrap()
    else {
        panic!("expected task");
    };
    assert!(
        rev_after_inflight.deleted_at.is_none(),
        "delivered held revision must not be archived when head-2 is in flight"
    );
    assert_eq!(rev_after_inflight.status, TaskStatus::Active);
    // Its spawning attempt is now abandoned; an execution reconcile must not
    // settle it on that.
    db.reconcile_product_executions(&rev_after_inflight.product_id).unwrap();
    let (WorkItem::Task(t) | WorkItem::Chore(t)) = db.get_work_item(&rev_id).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(t.status, TaskStatus::Active);

    // Next probe sees head-2 green: signal retirement and moot-revision sweep must
    // leave the held revision intact so releasing the hold moves it to in_review.
    probe.set_probe(PR, probe_ci_clean(PR, "head-2"));
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
    db.reconcile_product_executions(&rev_after_inflight.product_id).unwrap();
    let (WorkItem::Task(t) | WorkItem::Chore(t)) = db.get_work_item(&rev_id).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(t.status, TaskStatus::Active);
    db.finish_ci_continuation(PR).unwrap();
    db.release_review_hold(&rev_id, None).unwrap();

    let (WorkItem::Task(rev_after_green) | WorkItem::Chore(rev_after_green)) = db.get_work_item(&rev_id).unwrap()
    else {
        panic!("expected task");
    };
    assert!(
        rev_after_green.deleted_at.is_none(),
        "delivered held revision must not be archived when head-2 is green"
    );
    assert_eq!(rev_after_green.status, TaskStatus::InReview);
}

#[tokio::test]
async fn a_held_failed_card_reports_needs_attention_when_opt_out_label_suppresses_fix() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-opt-out", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    db.observe_ci_continuation(PR, "head-1", CiContinuationState::Failed)
        .unwrap();

    let mut failing = probe_ci_failing(PR, "head-1");
    failing.labels = vec!["boss/no-auto-rebase".to_owned()];
    let probe = StubProbe::new();
    probe.set_probe(PR, failing);
    let publisher = RecordingPublisher::default();
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;

    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(task.ci_continuation.as_deref(), Some("failed_needs_attention"));

    // Once the opt-out label is removed, the next failing probe clears the reason
    // and allows normal repair to proceed.
    probe.set_probe(PR, probe_ci_failing(PR, "head-1"));
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(task.ci_continuation.as_deref(), Some("failed"));
}

#[tokio::test]
async fn a_new_failing_head_keeps_the_no_repair_reason_recorded_for_it() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-new-head", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    db.observe_ci_continuation(PR, "head-1", CiContinuationState::Failed)
        .unwrap();

    let mut failing = probe_ci_failing(PR, "head-2");
    failing.labels = vec!["boss/no-auto-rebase".to_owned()];
    let probe = StubProbe::new();
    probe.set_probe(PR, failing);
    run_one_pass(&db, probe.as_ref(), &RecordingPublisher::default(), None, None, None).await;
    // The continuation pass observes the head after CI watch has run.
    db.observe_ci_continuation(PR, "head-2", CiContinuationState::Failed)
        .unwrap();

    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(task.ci_continuation.as_deref(), Some("failed_needs_attention"));
}

#[tokio::test]
async fn a_held_failed_card_deferred_on_a_main_red_wait_needs_attention() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-main-red", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    db.observe_ci_continuation(PR, "head-1", CiContinuationState::Failed)
        .unwrap();
    let (_, other) = make_chore_in_review(&db, "main-red-waiter", "https://github.com/foo/bar/pull/901");
    assert!(
        db.record_parent_main_red_wait(&other, "foo/bar", "ci/test", "main-sha", None)
            .unwrap()
    );

    let probe = StubProbe::new();
    probe.set_probe(PR, probe_ci_failing(PR, "head-1"));
    // The waiter keeps failing, so its wait stays active through the pass.
    let other_pr = "https://github.com/foo/bar/pull/901";
    probe.set_probe(other_pr, probe_ci_failing(other_pr, "other-head"));
    run_one_pass(&db, probe.as_ref(), &MainRedWaitPublisher::default(), None, None, None).await;

    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(task.ci_continuation.as_deref(), Some("failed_needs_attention"));
}

#[derive(Default)]
struct MainRedWaitPublisher(RecordingPublisher);

#[async_trait::async_trait]
impl boss_execution_contracts::ExecutionPublisher for MainRedWaitPublisher {
    async fn publish(&self, execution_id: &str, work_item_id: &str, status: &str, reason: &str) {
        self.0.publish(execution_id, work_item_id, status, reason).await;
    }
    async fn publish_work_item_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
        self.0.publish_work_item_changed(product_id, work_item_id, reason).await;
    }
    async fn publish_frontend_event_on_product(&self, product_id: &str, event: boss_protocol::FrontendEvent) {
        self.0.publish_frontend_event_on_product(product_id, event).await;
    }
    fn kick_scheduler(&self) {
        self.0.kick_scheduler();
    }
    fn feature_flag_enabled(&self, flag: &str) -> bool {
        flag == boss_feature_flags::CI_FIX_MAIN_RED_WAIT_FLAG
    }
}

struct ReconcileContinuationHost;

#[async_trait::async_trait]
impl crate::ConflictHandling for ReconcileContinuationHost {
    async fn on_conflict_detected(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: crate::ConflictResponse<'_>,
        _: &dyn PrStateChecker,
        _: &PendingMergeCheck,
        _: &PrLifecycleProbe,
    ) -> bool {
        false
    }

    async fn on_conflict_resolved(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: Option<&dyn CubeClient>,
        _: &PendingMergeCheck,
        _: crate::ConflictCleared<'_>,
    ) -> bool {
        false
    }

    fn retire_moot_conflict_revisions(&self, _: &WorkDb, _: &PendingMergeCheck, _: &[String]) -> usize {
        0
    }
}

#[async_trait::async_trait]
impl boss_observation_contracts::DesignDetection for ReconcileContinuationHost {
    async fn on_task_doc_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str) {}
    async fn on_task_doc_pr_merged(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: Option<&str>) {}
    async fn on_design_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str) {}
    async fn on_design_pr_merged(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str, _: Option<&str>) {}
}

impl crate::PopulationRequests for ReconcileContinuationHost {
    fn enqueue_from_merge(&self, _: &WorkDb, _: crate::PopulationRequest) {}
}

impl crate::LoopPasses for ReconcileContinuationHost {
    fn start_passes(&self) -> Box<dyn crate::SweepPasses> {
        unimplemented!()
    }
}

#[async_trait::async_trait]
impl crate::SweepHost for ReconcileContinuationHost {
    async fn reconcile_ci_continuations(
        &self,
        work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        _expected_urls: Option<&std::collections::HashSet<String>>,
    ) -> Vec<boss_work_db::CiContinuation> {
        for (url, result) in probes {
            if let Ok(probe) = result
                && let Some(head) = probe.head_ref_oid.as_deref()
            {
                let _ = work_db.satisfy_ci_continuation(url, head);
            }
        }
        Vec::new()
    }
}

#[tokio::test]
async fn targeted_reconcile_advances_a_passing_held_card() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-targeted", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    let probe = StubProbe::new();
    probe.set_probe(PR, probe_ci_clean(PR, "head-1"));
    let publisher = RecordingPublisher::default();
    let host = ReconcileContinuationHost;

    reconcile_batch(
        &db,
        probe.as_ref(),
        &publisher,
        None,
        None,
        Some(&host),
        &[PR.to_owned()],
    )
    .await;

    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected a task");
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(
        db.ci_continuation(PR).unwrap().unwrap().state,
        CiContinuationState::Released
    );
}

#[tokio::test]
async fn a_held_card_transitions_to_blocked_on_merge_conflict() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-conflict", PR);
    hold_for_ci(&db, &chore, PR, "head-1");

    let flipped = db.mark_chore_blocked_merge_conflict(&chore, PR).unwrap().is_some();
    assert!(flipped);
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected a task");
    };
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("merge_conflict"));
}

#[tokio::test]
async fn a_held_card_transitions_to_blocked_when_ci_attempts_are_exhausted() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held-exhausted", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    let product_id = match db.get_work_item(&chore).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.product_id,
        other => panic!("expected task: {other:?}"),
    };
    let attempt = db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id,
            work_item_id: chore.clone(),
            pr_url: PR.to_owned(),
            pr_number: 900,
            head_branch: "branch".to_owned(),
            head_sha_at_trigger: "head-1".to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: "[]".to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: Some("head-1".to_owned()),
        })
        .unwrap()
        .unwrap();

    let flipped = db
        .mark_chore_blocked_ci_signal(&chore, PR, Some(&attempt.id), "ci_failure_exhausted")
        .unwrap()
        .is_some();
    assert!(flipped);
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected a task");
    };
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure_exhausted"));
}
