use super::*;

use std::time::Duration;

/// Two incomplete project tasks: the reconciler's ordinal-chain rule makes
/// only the first `ready` and forces the second to `waiting_dependency`,
/// even when the second has no `blocks` prerequisites. That disagreement
/// with the dispatcher is what made the ready-window race reachable.
fn two_incomplete_project_tasks(db: &WorkDb) -> (String, Task, Task) {
    let product = create_test_product(db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Claimed dispatch project".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let first = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("First")
                .build(),
        )
        .unwrap();
    let second = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Second")
                .build(),
        )
        .unwrap();
    complete_design_for_project(db, &project.id);
    (product.id, first, second)
}

#[test]
fn claim_execution_for_dispatch_is_a_ready_to_claimed_cas() {
    let db = WorkDb::open(temp_db_path("claim-cas")).unwrap();
    let (product_id, first, _) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();

    assert_eq!(
        db.claim_execution_for_dispatch(&execution_id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Claimed
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&execution_id).unwrap(),
        DispatchClaimOutcome::AlreadyHeld
    );
}

#[test]
fn claim_execution_for_dispatch_rejects_waiting_dependency() {
    let db = WorkDb::open(temp_db_path("claim-reject-waiting")).unwrap();
    let (product_id, _, second) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&second.id)).unwrap()[0].id.clone();
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::WaitingDependency
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&execution_id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
}

#[test]
fn release_dispatch_claim_reverts_claimed_to_ready() {
    let db = WorkDb::open(temp_db_path("release-claim")).unwrap();
    let (product_id, first, _) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    db.claim_execution_for_dispatch(&execution_id).unwrap();
    assert!(db.release_dispatch_claim(&execution_id).unwrap());
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(!db.release_dispatch_claim(&execution_id).unwrap());
}

#[test]
fn reconciler_does_not_overwrite_a_claimed_later_ordinal_project_task() {
    let db = WorkDb::open(temp_db_path("reconcile-claimed")).unwrap();
    let (product_id, first, second) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();

    let first_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    let second_id = db.list_executions(Some(&second.id)).unwrap()[0].id.clone();
    assert_eq!(db.get_execution(&first_id).unwrap().status, ExecutionStatus::Ready);
    assert_eq!(
        db.get_execution(&second_id).unwrap().status,
        ExecutionStatus::WaitingDependency
    );

    // Dispatcher treated this row as independently ready (empty prerequisite
    // list) and picked it up. The ordinal-chain reconciler still wants it
    // `waiting_dependency`.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
            [&second_id],
        )
        .unwrap();
    }
    assert_eq!(
        db.claim_execution_for_dispatch(&second_id).unwrap(),
        DispatchClaimOutcome::Won
    );

    let result = db.reconcile_product_executions(&product_id).unwrap();
    assert!(
        result.updated.iter().all(|e| e.id != second_id),
        "reconciler must not clobber a claimed spawn; updated={:?}",
        result
            .updated
            .iter()
            .map(|e| (&e.id, e.status.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        db.get_execution(&second_id).unwrap().status,
        ExecutionStatus::Claimed,
        "claimed execution must survive the ordinal-chain waiting_dependency flip"
    );
    assert_eq!(db.get_execution(&first_id).unwrap().status, ExecutionStatus::Ready);
}

#[test]
fn start_execution_run_accepts_claimed_and_still_rejects_waiting_dependency() {
    let db = WorkDb::open(temp_db_path("start-from-claimed")).unwrap();
    let (product_id, first, second) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let claimed_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    let waiting_id = db.list_executions(Some(&second.id)).unwrap()[0].id.clone();
    db.claim_execution_for_dispatch(&claimed_id).unwrap();

    let (execution, _run) = db
        .start_execution_run(&claimed_id, "worker-1", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    assert_eq!(execution.status, ExecutionStatus::Running);

    let err = db
        .start_execution_run(&waiting_id, "worker-1", "repo", "lease", "ws", "/tmp/ws")
        .unwrap_err();
    assert!(
        err.to_string().contains("waiting_dependency"),
        "readiness guard must still reject waiting_dependency; got {err}"
    );
}

#[test]
fn record_pre_start_failure_from_claimed_retries_as_ready() {
    let db = WorkDb::open(temp_db_path("pre-start-from-claimed")).unwrap();
    let (product_id, first, second) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let claimed_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    let waiting_id = db.list_executions(Some(&second.id)).unwrap()[0].id.clone();
    db.claim_execution_for_dispatch(&claimed_id).unwrap();

    let (execution, run, outcome) = db
        .record_pre_start_failure(
            &claimed_id,
            "worker-1",
            Some("repo"),
            "cube lease failed after claim",
            &[Duration::from_secs(5)],
        )
        .unwrap();
    assert!(run.is_none());
    assert!(matches!(outcome, PreStartFailureOutcome::Retry { .. }));
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(execution.pre_start_failure_count, 1);

    let err = db
        .record_pre_start_failure(
            &waiting_id,
            "worker-1",
            None,
            "should not record",
            &[Duration::from_secs(5)],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("waiting_dependency"),
        "pre-start-failure guard must still reject waiting_dependency; got {err}"
    );
}

#[test]
fn downgrade_ready_to_waiting_dependency_accepts_claimed() {
    let db = WorkDb::open(temp_db_path("downgrade-claimed")).unwrap();
    let (product_id, first, _) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    db.claim_execution_for_dispatch(&execution_id).unwrap();
    assert!(db.downgrade_ready_to_waiting_dependency(&execution_id).unwrap());
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::WaitingDependency
    );
}

#[test]
fn request_execution_reuses_claimed_row_when_live_oracle_is_false() {
    let db = WorkDb::open(temp_db_path("request-claimed-reuse")).unwrap();
    let (product_id, first, _) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    assert_eq!(
        db.claim_execution_for_dispatch(&execution_id).unwrap(),
        DispatchClaimOutcome::Won
    );

    let reused = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(first.id.clone()).build(),
            |_| false,
        )
        .unwrap();

    assert_eq!(
        reused.id, execution_id,
        "a claimed row with no work_runs must be reused, not abandoned"
    );
    assert_eq!(reused.status, ExecutionStatus::Claimed);
    let rows = db.list_executions(Some(&first.id)).unwrap();
    assert_eq!(rows.len(), 1, "must not mint a duplicate ready execution: {rows:?}");
    assert_eq!(rows[0].status, ExecutionStatus::Claimed);
}

#[test]
fn reconcile_does_not_create_duplicate_execution_for_claimed_revision() {
    let db = WorkDb::open(temp_db_path("revision-no-dup-claimed")).unwrap();
    let product_id = make_revision_product(&db, "no-dup-claimed");
    let pr_url = "https://github.com/spinyfin/mono/pull/2823";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    let revision_id = insert_revision_row(&db, &product_id, &parent_id);

    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1, "first reconcile must create exactly one execution");
    assert_eq!(execs[0].1, "ready");
    assert_eq!(
        db.claim_execution_for_dispatch(&execs[0].0).unwrap(),
        DispatchClaimOutcome::Won
    );

    db.reconcile_product_executions(&product_id).unwrap();
    let after = executions_for(&db, &revision_id);
    assert_eq!(
        after.len(),
        1,
        "reconcile must not mint a duplicate while a claimed revision spawn is in flight: {after:?}"
    );
    assert_eq!(after[0].1, "claimed");
}

#[test]
fn merge_cancel_reconcile_does_not_mint_over_an_older_live_execution() {
    let db = WorkDb::open(temp_db_path("merge-cancel-live-guard")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Continue merged review");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'followup', status = 'todo', autostart = 1 WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    }
    let live = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let cancelled = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Cancelled)
                .preferred_workspace_id("mono-agent-003")
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET created_at = '2026-09-02T00:00:00Z' WHERE id = ?1",
            [&live.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET created_at = '2026-09-02T00:00:01Z' WHERE id = ?1",
            [&cancelled.id],
        )
        .unwrap();
    }

    let result = db.reconcile_product_executions(&product.id).unwrap();

    assert!(result.created.is_empty(), "a live execution already owns the work item");
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(executions.len(), 2);
    assert!(executions.iter().any(|execution| execution.id == live.id));
}

#[test]
fn release_stale_claimed_executions_reverts_leftover_claimed_rows() {
    let db = WorkDb::open(temp_db_path("stale-claimed")).unwrap();
    let (product_id, first, _) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    db.claim_execution_for_dispatch(&execution_id).unwrap();

    let released = db.release_stale_claimed_executions().unwrap();
    assert_eq!(released, vec![execution_id.clone()]);
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
    assert!(db.release_stale_claimed_executions().unwrap().is_empty());
}

#[test]
fn board_restore_does_not_take_a_drains_claim() {
    let db = WorkDb::open(temp_db_path("board-restore-claimed")).unwrap();
    let (product_id, first, _) = two_incomplete_project_tasks(&db);
    db.reconcile_product_executions(&product_id).unwrap();
    let execution_id = db.list_executions(Some(&first.id)).unwrap()[0].id.clone();
    assert!(db.restore_ready_to_waiting_dependency(&execution_id).unwrap());
    db.request_execution(
        boss_protocol::RequestExecutionInput::builder()
            .work_item_id(&first.id)
            .build(),
    )
    .unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&execution_id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert!(!db.restore_ready_to_waiting_dependency(&execution_id).unwrap());
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Claimed
    );
}

#[test]
fn gating_demotion_records_waiting_dependency_and_blocker_overwriting_dispatching() {
    let db = WorkDb::open(temp_db_path("gating-demote-wait-reason")).unwrap();
    let product = create_test_product(&db);
    let prereq = create_test_chore(&db, product.id.clone(), "Prerequisite PR");
    let dependent = create_test_chore_manual(&db, product.id.clone(), "Dependent PR");
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();

    // Case 1: Host selection demotion after `dispatching` was already stamped.
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(dependent.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Claimed)
                .build(),
        )
        .unwrap();
    db.set_dispatch_wait_reason(&exec.id, "dispatching").unwrap();
    assert!(
        db.downgrade_ready_to_waiting_dependency_with_blocker(&exec.id, Some(&prereq.id))
            .unwrap()
    );
    let after = db.get_execution(&exec.id).unwrap();
    assert_eq!(after.status, ExecutionStatus::WaitingDependency);
    let snap = db.dispatch_wait_snapshot(&exec.id).unwrap();
    assert_eq!(snap.reason.as_deref(), Some("waiting_dependency"));
    assert_eq!(snap.blocker_id.as_deref(), Some(prereq.id.as_str()));
    assert!(snap.since.is_some());
    let runtime = db.get_task_runtime(&dependent.id).unwrap();
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("waiting_dependency"));
    assert_eq!(
        runtime.dispatch_wait_blocker.as_ref().map(|b| b.work_item_id.as_str()),
        Some(prereq.id.as_str())
    );
    assert!(
        runtime
            .dispatch_wait_label
            .as_deref()
            .is_some_and(|label| label.contains("Prerequisite PR")),
        "expected label naming prerequisite, got {:?}",
        runtime.dispatch_wait_label
    );

    // Case 2: Claim-time demotion (`claim_execution_for_dispatch`) also records wait + blocker.
    let exec2 = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(dependent.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.set_dispatch_wait_reason(&exec2.id, "pool_exhausted").unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&exec2.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    let after2 = db.get_execution(&exec2.id).unwrap();
    assert_eq!(after2.status, ExecutionStatus::WaitingDependency);
    let snap2 = db.dispatch_wait_snapshot(&exec2.id).unwrap();
    assert_eq!(snap2.reason.as_deref(), Some("waiting_dependency"));
    assert_eq!(snap2.blocker_id.as_deref(), Some(prereq.id.as_str()));
    assert!(snap2.since.is_some());
}

fn review_batch_input(cycle_root_id: String, pr_url: &str, pr_number: i64, target_sha: &str) -> ReviewBatchCreateInput {
    use boss_protocol::{ReviewClassification, ReviewLanguageBucket, ReviewProfile};
    let classification = ReviewClassification::builder()
        .changed_files(vec![
            "tools/boss/engine/dispatch/src/coordinator/execution.rs".to_owned(),
        ])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(ReviewProfile::Standard)
        .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
        .additions(12)
        .deletions(3)
        .build();
    ReviewBatchCreateInput::builder()
        .cycle_root_id(cycle_root_id)
        .base_sha("base-sha")
        .classification(classification)
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(pr_number)
        .pr_url(pr_url)
        .target_sha(target_sha)
        .build()
}

#[tokio::test]
async fn prereq_done_requeues_parked_review_batch_members_and_emits_dispatch_ready() {
    let db = WorkDb::open(temp_db_path("prereq-wakes-review-batch")).unwrap();
    let product = create_test_product(&db);
    let prereq = create_test_chore(&db, product.id.clone(), "Prerequisite PR");
    let dependent = create_test_chore_manual(&db, product.id.clone(), "Reviewed PR");
    let pr_url = "https://github.com/example/repo/pull/4329";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', autostart = 0, pr_url = ?2 WHERE id = ?1",
            params![dependent.id, pr_url],
        )
        .unwrap();

    // Create a pre-merge review batch with both Claude and Codex reviewers.
    let ReviewBatchDispatch::Created { executions, .. } = db
        .create_pre_merge_review_batch(
            review_batch_input(dependent.id.clone(), pr_url, 4329, "cee113c"),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected new pre-merge review batch");
    };
    assert_eq!(executions.len(), 2);

    // Wire the blocking prerequisite and park both reviewers as host selection does.
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();
    for exec in &executions {
        db.set_dispatch_wait_reason(&exec.id, "dispatching").unwrap();
        assert!(
            db.downgrade_ready_to_waiting_dependency_with_blocker(&exec.id, Some(&prereq.id))
                .unwrap()
        );
    }

    let mut sub = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::DispatchReady,
    ));

    // Mark the prerequisite done — both review-batch members must immediately
    // re-queue to `ready` with cleared wait state and emit DispatchReady.
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    for exec in &executions {
        let after = db.get_execution(&exec.id).unwrap();
        assert_eq!(
            after.status,
            ExecutionStatus::Ready,
            "review batch member {} must re-queue immediately when prereq completes",
            exec.id
        );
        let snap = db.dispatch_wait_snapshot(&exec.id).unwrap();
        assert_eq!(snap.reason, None, "wait reason must clear on re-queue");
        assert_eq!(snap.blocker_id, None, "blocker_id must clear on re-queue");
        assert_eq!(snap.since, None, "wait_since must clear on re-queue");
    }
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), sub.recv())
            .await
            .expect("DispatchReady must be published promptly"),
        Some(boss_event_bus::Event::DispatchReady),
        "re-queuing parked executions must publish Event::DispatchReady for the next drain pass"
    );
}

#[test]
fn multiple_prereqs_refreshes_blocker_then_wakes_on_final_prereq_completion() {
    let db = WorkDb::open(temp_db_path("multi-prereq-refresh")).unwrap();
    let product = create_test_product(&db);
    let prereq_a = create_test_chore(&db, product.id.clone(), "Prereq A");
    let prereq_b = create_test_chore(&db, product.id.clone(), "Prereq B");
    let dependent = create_test_chore_manual(&db, product.id.clone(), "Reviewed PR");
    let pr_url = "https://github.com/example/repo/pull/4330";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', autostart = 0, pr_url = ?2 WHERE id = ?1",
            params![dependent.id, pr_url],
        )
        .unwrap();
    let ReviewBatchDispatch::Created { executions, .. } = db
        .create_pre_merge_review_batch(
            review_batch_input(dependent.id.clone(), pr_url, 4330, "abc1234"),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected new pre-merge review batch");
    };
    for prereq in [&prereq_a, &prereq_b] {
        db.add_dependency(AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: prereq.id.clone(),
            relation: None,
        })
        .unwrap();
    }
    for exec in &executions {
        assert!(
            db.downgrade_ready_to_waiting_dependency_with_blocker(&exec.id, Some(&prereq_a.id))
                .unwrap()
        );
    }

    // First prerequisite finishes: executions stay waiting_dependency, blocker refreshes to B.
    db.update_work_item(
        &prereq_a.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    for exec in &executions {
        assert_eq!(
            db.get_execution(&exec.id).unwrap().status,
            ExecutionStatus::WaitingDependency
        );
        let snap = db.dispatch_wait_snapshot(&exec.id).unwrap();
        assert_eq!(snap.reason.as_deref(), Some("waiting_dependency"));
        assert_eq!(snap.blocker_id.as_deref(), Some(prereq_b.id.as_str()));
    }

    // Final prerequisite finishes: both executions re-queue to Ready immediately.
    db.update_work_item(
        &prereq_b.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    for exec in &executions {
        assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Ready);
        let snap = db.dispatch_wait_snapshot(&exec.id).unwrap();
        assert_eq!(snap.reason, None);
        assert_eq!(snap.blocker_id, None);
    }
}
