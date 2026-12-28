use super::*;
use boss_work_db::WorkDbTestCreators;

#[test]
fn ssh_review_deferral_records_hold_without_launch_metadata() {
    let (_dir, db) = crate::test_support::open_db();
    let mut adapter = ssh_adapter("spoke", "unused");
    adapter.work_db = Arc::new(db);
    let product = crate::test_support::create_test_product(&adapter.work_db);
    let task = crate::test_support::create_test_chore(&adapter.work_db, &product.id, "Review");
    let execution = crate::test_support::create_ready_chore_execution(&adapter.work_db, &task.id);
    let outcome = adapter.deferred_review_outcome(&execution, boss_github::GITHUB_PAUSED_MESSAGE.into());
    assert!(matches!(outcome.wait_state, RunWaitState::Deferred));
    assert!(outcome.spawn_config.is_none());
    assert!(outcome.attention.is_none());
    let held = adapter.work_db.get_execution(&execution.id).unwrap();
    assert_eq!(
        held.dispatch_wait_reason.as_deref(),
        Some(boss_github::GITHUB_PAUSED_MESSAGE)
    );
}

/// Drive a deferred spawn through `schedule_execution`, then run the
/// recovery sweeps. A paused design-doc read must leave the review
/// `ready` with a named hold (not `waiting_dependency`), and resuming
/// GitHub traffic must let the ordinary scheduler dispatch it again.
#[tokio::test(flavor = "current_thread")]
async fn paused_review_defers_to_ready_and_resumes_after_sweeps() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::lifecycle_adapter::CoreCoordinatorConstructors;
    use boss_protocol::{
        CreateProjectInput, CreateTaskInput, ExecutionKind, ExecutionStatus, SetProjectDesignDocInput, WorkItemPatch,
    };

    struct RestoreThreadTraffic;
    impl Drop for RestoreThreadTraffic {
        fn drop(&mut self) {
            boss_github::set_github_traffic_enabled_for_thread_for_test(None);
        }
    }
    let _restore_traffic = RestoreThreadTraffic;
    // Scheduler kicks run on this current-thread runtime, so a
    // thread-local gate reaches them without racing parallel tests.
    boss_github::set_github_traffic_enabled_for_thread_for_test(Some(false));
    assert!(boss_github::is_github_traffic_paused());

    const PR_URL: &str = "https://github.com/org/repo/pull/42";

    struct FirstSpawnThenAlive {
        db: Arc<WorkDb>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ExecutionRunner for FirstSpawnThenAlive {
        async fn run_execution(
            &self,
            _worker_id: &str,
            execution: &WorkExecution,
            _work_item: &WorkItem,
            _workspace_path: &Path,
            _cube_change_id: Option<&str>,
        ) -> Result<RunOutcome> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                // This is the contract the real PaneSpawnRunner keeps
                // when its design-doc read observes paused traffic.
                self.db
                    .set_dispatch_wait_reason(&execution.id, boss_github::GITHUB_PAUSED_MESSAGE)
                    .unwrap();
                return Ok(RunOutcome {
                    wait_state: RunWaitState::Deferred,
                    result_summary: Some(format!("Review deferred: {}", boss_github::GITHUB_PAUSED_MESSAGE)),
                    attention: None,
                    slot_id: None,
                    spawn_config: None,
                });
            }
            Ok(RunOutcome {
                wait_state: RunWaitState::WorkerPaneAlive,
                result_summary: Some("resumed reviewer spawned".to_owned()),
                attention: None,
                slot_id: None,
                spawn_config: None,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap());
    let product = crate::test_support::create_test_product_with_repo(&db, "Boss", Some("git@github.com:org/repo.git"));
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("review-guides")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    db.set_project_design_doc(SetProjectDesignDocInput {
        project_id: project.id.clone(),
        unset: false,
        design_doc_path: Some("docs/design.md".into()),
        design_doc_branch: Some("main".into()),
        design_doc_repo_remote_url: None,
    })
    .unwrap();
    assert!(matches!(
        db.resolve_project_design_doc(&project.id, |_| None).unwrap().state,
        boss_protocol::ProjectDesignDocState::Resolved { .. }
    ));
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Review the PR")
                .description("Review the implementation.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR_URL.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = db
        .create_execution(
            crate::work::CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .pr_url(PR_URL)
                .build(),
        )
        .unwrap();

    let runner = Arc::new(FirstSpawnThenAlive {
        db: db.clone(),
        calls: AtomicUsize::new(0),
    });
    let sink = crate::dispatch_events::RecordingDispatchEventSink::new();
    let mut coord = crate::coordinator::ExecutionCoordinator::new(
        db.clone(),
        boss_execution_contracts::WorkerPool::new(1),
        Arc::new(crate::test_support::AlwaysSucceedsCube),
        runner.clone(),
    );
    coord.set_dispatch_events(Arc::new(sink.clone()));
    coord.set_review_pool(boss_execution_contracts::WorkerPool::new_review(1));
    let coordinator = Arc::new(coord);
    // The ordinary scheduler holds the review before any lease or runner
    // call while traffic is paused.
    coordinator.drain_ready_queue_for_test().await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    let pre_dispatch = db.get_execution(&execution.id).unwrap();
    assert_eq!(pre_dispatch.status, ExecutionStatus::Ready);
    assert_eq!(
        pre_dispatch.dispatch_wait_reason.as_deref(),
        Some(boss_github::GITHUB_PAUSED_MESSAGE)
    );
    assert!(pre_dispatch.cube_lease_id.is_none());

    coordinator
        .schedule_execution_for_test(
            &execution,
            "review-1",
            boss_execution_contracts::DispatchAdmission::Queued,
        )
        .await
        .unwrap();

    let mut held = db.get_execution(&execution.id).unwrap();
    for _ in 0..500 {
        if held.status == ExecutionStatus::Ready
            && held.dispatch_wait_reason.as_deref() == Some(boss_github::GITHUB_PAUSED_MESSAGE)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        held = db.get_execution(&execution.id).unwrap();
    }

    // None of the recovery sweeps may cancel, re-fire, or strand the
    // deferred review while the pause is still in force.
    crate::dep_unblock_sweep::run_one_pass(&db).await;
    let recovery = crate::pr_review_recovery::run_one_pass(
        &db,
        coordinator.clone(),
        &sink,
        Arc::new(crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open)),
    )
    .await;
    assert_eq!(
        recovery.refired,
        0,
        "executions after recovery: {:?}",
        db.list_executions(Some(&task.id)).unwrap()
    );
    let failure_recovery = crate::dispatch_failure_recovery_sweep::run_one_pass_with_pr_checker(
        &db,
        coordinator.clone(),
        &sink,
        &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
    )
    .await;
    assert_eq!(failure_recovery.redispatched, 0);
    assert_eq!(failure_recovery.review_not_admitted, 0);
    assert!(db.list_dead_pr_review_candidates().unwrap().is_empty());

    held = db.get_execution(&execution.id).unwrap();
    assert_eq!(held.status, ExecutionStatus::Ready, "{held:?}");
    assert_eq!(
        held.dispatch_wait_reason.as_deref(),
        Some(boss_github::GITHUB_PAUSED_MESSAGE)
    );
    assert!(
        held.cube_lease_id.is_none(),
        "deferral must release the lease: {held:?}"
    );
    let deferred_events = sink.events_for(&execution.id).await;
    assert!(
        !deferred_events
            .iter()
            .any(|event| event.stage == "pane_spawned" && event.outcome == "ok"),
        "deferral must not look like a successful pane spawn: {deferred_events:?}"
    );
    assert!(
        deferred_events
            .iter()
            .any(|event| event.stage == "pane_spawned" && event.outcome == "skipped"),
        "deferral must emit pane_spawned/skipped: {deferred_events:?}"
    );
    assert_eq!(
        db.launched_driver_slug(&execution.id).unwrap(),
        None,
        "deferral must not persist a launch record"
    );
    assert_eq!(
        db.list_executions(Some(&task.id)).unwrap().len(),
        1,
        "the paused review must not be re-fired as a new execution"
    );

    boss_github::set_github_traffic_enabled_for_thread_for_test(Some(true));
    coordinator.drain_ready_queue_for_test().await;
    let mut resumed = db.get_execution(&execution.id).unwrap();
    for _ in 0..200 {
        if resumed.status == ExecutionStatus::Running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        resumed = db.get_execution(&execution.id).unwrap();
    }
    assert_eq!(resumed.status, ExecutionStatus::Running, "{resumed:?}");
    assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
}

/// A deferred remote review never launches a provider, so it must be recorded
/// as never having reached it and count as $0 against the Bedrock budget.
#[tokio::test]
async fn ssh_deferred_review_marks_the_run_never_reached_and_counts_as_zero() {
    use boss_protocol::{CreateProjectInput, CreateTaskInput, SetProjectDesignDocInput, WorkItemPatch};

    struct RestoreThreadTraffic;
    impl Drop for RestoreThreadTraffic {
        fn drop(&mut self) {
            boss_github::set_github_traffic_enabled_for_thread_for_test(None);
            SKIP_WRAPPER_CHECK.with(|skip| skip.set(false));
        }
    }
    let _restore = RestoreThreadTraffic;
    boss_github::set_github_traffic_enabled_for_thread_for_test(Some(false));
    SKIP_WRAPPER_CHECK.with(|skip| skip.set(true));

    const PR_URL: &str = "https://github.com/org/repo/pull/42";
    let (_dir, db) = crate::test_support::open_db();
    let mut adapter = ssh_adapter("spoke", "unused");
    adapter.work_db = Arc::new(db);
    let db = adapter.work_db.clone();
    let product = crate::test_support::create_test_product_with_repo(&db, "Boss", Some("git@github.com:org/repo.git"));
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("review-guides")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    db.set_project_design_doc(SetProjectDesignDocInput {
        project_id: project.id.clone(),
        unset: false,
        design_doc_path: Some("docs/design.md".into()),
        design_doc_branch: Some("main".into()),
        design_doc_repo_remote_url: None,
    })
    .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Review the PR")
                .description("Review the implementation.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR_URL.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let ready = db
        .create_execution(
            crate::work::CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(boss_protocol::ExecutionKind::PrReview)
                .status(boss_protocol::ExecutionStatus::Ready)
                .pr_url(PR_URL)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET driver = ?2 WHERE id = ?1",
            rusqlite::params![ready.id, boss_protocol::DRIVER_SLUG_BEDROCK],
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(&ready.id, "review-1", "foo", "lease-1", "foo-agent-001", "/tmp/ws")
        .unwrap();
    let item = db.get_work_item(&task.id).unwrap();

    let outcome = adapter
        .spawn_worker("review-1", &execution, &item, Path::new("/tmp/ws"), Some("change-1"))
        .await
        .unwrap();
    assert!(matches!(outcome.wait_state, RunWaitState::Deferred), "{outcome:?}");
    drop(outcome);

    assert!(
        db.run_provider_never_reached(&run.id).unwrap(),
        "a deferred remote review never reached its provider"
    );
    let status = db.bedrock_monthly_budget_status().unwrap();
    assert!(!status.held, "{status:?}");
    assert_eq!(status.spent_microusd, Some(0), "{status:?}");
}
