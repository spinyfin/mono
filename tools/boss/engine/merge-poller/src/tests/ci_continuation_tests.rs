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
