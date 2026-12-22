use super::helpers::*;
use boss_engine_runtime::conflict_watch::on_conflict_detected;
use boss_engine_runtime::merge_poller::{OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState};
use boss_engine_runtime::work::{PendingMergeCheck, PrOpenState, StaticPrStateChecker};

#[tokio::test]
async fn scheduling_cube_refusal_survives_watcher_probes_and_recovers() {
    scheduling_refusal_survives(false).await;
}

#[tokio::test]
async fn structured_scheduling_refusal_survives_watcher_probes_and_recovers() {
    scheduling_refusal_survives(true).await;
}

async fn scheduling_refusal_survives(structured: bool) {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let repo = "git@github.com:foo/bar.git";
    let product = create_test_product_with_repo(&db, "Conflicts", Some(repo));
    let parent = create_test_chore_manual(&db, product.id.clone(), "Conflicting PR");
    let pr = "https://github.com/foo/bar/pull/42";
    db.update_work_item(
        &parent.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: parent.id.clone(),
        product_id: product.id.clone(),
        pr_url: pr.into(),
    };
    let probe = PrLifecycleProbe::builder()
        .url(pr)
        .state(PrLifecycleState::Open(OpenPrStatus::conflict_only()))
        .head_ref_oid("head")
        .base_ref_oid("base")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    let checker = StaticPrStateChecker(PrOpenState::Open);
    let publisher = RecordingPublisher::default();
    // Worker fallback is still allowed when mechanical resolution is disabled.
    assert!(on_conflict_detected(&db, &publisher, None, &checker, &candidate, &probe).await);
    let attempt = db
        .latest_conflict_resolution_for_work_item(&parent.id)
        .unwrap()
        .unwrap();
    let revision = attempt.revision_task_id.clone().unwrap();
    // The revision's creation-time execution is superseded by the one below.
    for queued in db.list_executions(Some(&revision)).unwrap() {
        if !queued.status.is_terminal() {
            db.cancel_execution(&queued.id).unwrap();
        }
    }
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(repo)
                .pr_url(pr)
                .build(),
        )
        .unwrap();
    let diagnostic = "cube cannot move pr/42: cube will not pick a side with unique content; inspect jj log; jj bookmark set pr/42 -r head --allow-backwards";
    let cube = Arc::new(FakeCubeClient {
        goto_cube_error: Some(if structured {
            serde_json::json!({"error": diagnostic, "error_kind": "workspace_positioning_refused", "retryable": false})
                .to_string()
        } else {
            diagnostic.into()
        }),
        ..Default::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(if structured {
            vec![Duration::from_secs(60); 3]
        } else {
            // Unclassified Cube envelopes retry through the pre-start budget.
            Vec::new()
        }),
    );
    let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
    let result = coordinator
        .schedule_execution_for_test(&exec, &worker, DispatchAdmission::Queued)
        .await;
    assert!(result.unwrap_err().to_string().contains("unique content"));
    let failed = db.get_execution(&exec.id).unwrap();
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(failed.pre_start_failure_count, 1, "no identical scheduling retries");
    for _ in 0..8 {
        on_conflict_detected(&db, &publisher, Some(cube.as_ref()), &checker, &candidate, &probe).await;
    }
    let stopped = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert!(boss_engine_runtime::work::conflict_workspace_failed(&stopped));
    assert_eq!(stopped.revision_task_id.as_deref(), Some(revision.as_str()));
    let WorkItem::Task(retained) = db.get_work_item(&revision).unwrap() else {
        panic!()
    };
    if structured {
        assert_eq!(retained.status, TaskStatus::Blocked);
        assert_eq!(
            retained.blocked_reason.as_deref(),
            Some("workspace_positioning_refused")
        );
    } else {
        assert_eq!(retained.status, TaskStatus::Todo);
        assert_eq!(
            retained.dispatch_failed_reason.as_deref(),
            Some("cube_workspace_positioning_failed")
        );
        assert!(retained.dispatch_failed_error.unwrap().contains(diagnostic));
    }
    assert!(retained.deleted_at.is_none());
    let WorkItem::Chore(blocked) = db.get_work_item(&parent.id).unwrap() else {
        panic!()
    };
    let detail = blocked.blocked_detail.unwrap();
    assert!(detail.contains(diagnostic), "{detail}");
    if structured {
        assert!(!detail.contains("error_kind"), "{detail}");
        assert!(!detail.contains("\"retryable\""), "{detail}");
    }
    let items = db.list_attention_items_for_work_item(&parent.id).unwrap();
    assert_eq!(items.len(), 1);
    assert!(items[0].body_markdown.contains(diagnostic));
    if structured {
        assert!(
            !items[0].body_markdown.contains("error_kind"),
            "{}",
            items[0].body_markdown
        );
    }
    assert_eq!(
        db.list_conflict_resolutions(None, &[], Some(&parent.id), None)
            .unwrap()
            .len(),
        1
    );

    let repaired = Arc::new(FakeCubeClient::default());
    assert!(on_conflict_detected(&db, &publisher, Some(repaired.as_ref()), &checker, &candidate, &probe).await);
    assert!(on_conflict_detected(&db, &publisher, None, &checker, &candidate, &probe).await);
    let resumed = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    let next_revision = resumed.revision_task_id.unwrap();
    assert_ne!(next_revision, revision);
    let next = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(next_revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(repo)
                .pr_url(pr)
                .build(),
        )
        .unwrap();
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        repaired,
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..Default::default()
        }),
    ));
    let worker = coordinator.worker_pool().claim_worker(&next.id, None).await.unwrap();
    coordinator
        .schedule_execution_for_test(&next, &worker, DispatchAdmission::Queued)
        .await
        .unwrap();
    assert_eq!(db.get_execution(&next.id).unwrap().status, ExecutionStatus::Running);
    assert_eq!(
        db.list_attention_items_for_work_item(&parent.id).unwrap()[0].status,
        "resolved"
    );
}

/// A structured refusal on a conflict revision fails the attempt and holds the
/// revision. The recheck sweep must not mint a replacement while that attempt
/// still owns recovery.
#[tokio::test]
async fn recheck_sweep_does_not_mint_a_conflict_revision_after_structured_refusal() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let (_parent, attempt, revision, exec_id) = conflict_revision_fixture(&db, None).await;
    let exec = db.get_execution(&exec_id).unwrap();
    let diagnostic = "cube will not pick a side with unique content";
    let cube = Arc::new(FakeCubeClient {
        goto_cube_error: Some(
            serde_json::json!({
                "error": diagnostic,
                "error_kind": "workspace_positioning_refused",
                "retryable": false
            })
            .to_string(),
        ),
        ..Default::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube,
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![Duration::from_secs(60); 3]),
    );
    let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
    assert!(
        coordinator
            .schedule_execution_for_test(&exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert!(boss_engine_runtime::work::conflict_workspace_failed(
        &db.get_conflict_resolution(&attempt).unwrap().unwrap()
    ));
    let after_refusal = db.list_executions(Some(&revision)).unwrap().len();

    let checker: Arc<dyn boss_engine_runtime::work::PrStateChecker> = Arc::new(
        boss_engine_runtime::work::FakePrStateChecker::always(boss_engine_runtime::work::PrOpenState::Open)
            .with_head_sha("a".repeat(40))
            .with_head_ref_name("feature"),
    );
    let outcome =
        boss_engine_runtime::positioning_refusal_recheck_sweep::run_one_pass(&db, &coordinator, &checker).await;
    assert_eq!(outcome.restarted, 0, "sweep must not mint a replacement execution");
    assert_eq!(db.list_executions(Some(&revision)).unwrap().len(), after_refusal);
    let WorkItem::Task(held) = db.get_work_item(&revision).unwrap() else {
        panic!()
    };
    assert_eq!(held.status, TaskStatus::Blocked);
    assert_eq!(held.blocked_reason.as_deref(), Some("workspace_positioning_refused"));
}

const PR_URL: &str = "https://github.com/foo/bar/pull/42";
const REPO: &str = "git@github.com:foo/bar.git";

/// A parent PR with a conflict attempt, its revision, and a ready execution
/// for that revision, with the parent optionally held by a foreign blocker.
async fn conflict_revision_fixture(db: &Arc<WorkDb>, blocker: Option<&str>) -> (String, String, String, String) {
    seed_local_claude_driver(db);
    let product = create_test_product_with_repo(db, "Conflicts", Some(REPO));
    let parent = create_test_chore_manual(db, product.id.clone(), "Conflicting PR");
    db.update_work_item(
        &parent.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR_URL.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: parent.id.clone(),
        product_id: product.id.clone(),
        pr_url: PR_URL.into(),
    };
    let probe = PrLifecycleProbe::builder()
        .url(PR_URL)
        .state(PrLifecycleState::Open(OpenPrStatus::conflict_only()))
        .head_ref_oid("head")
        .base_ref_oid("base")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    let checker = StaticPrStateChecker(PrOpenState::Open);
    on_conflict_detected(db, &RecordingPublisher::default(), None, &checker, &candidate, &probe).await;
    let attempt = db
        .latest_conflict_resolution_for_work_item(&parent.id)
        .unwrap()
        .unwrap();
    let revision = attempt.revision_task_id.clone().unwrap();
    for queued in db.list_executions(Some(&revision)).unwrap() {
        if !queued.status.is_terminal() {
            db.cancel_execution(&queued.id).unwrap();
        }
    }
    if let Some(reason) = blocker {
        db.update_work_item(
            &parent.id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some(reason.into()),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(REPO)
                .pr_url(PR_URL)
                .build(),
        )
        .unwrap();
    (parent.id, attempt.id, revision, exec.id)
}

#[tokio::test]
async fn scheduling_refusal_under_a_foreign_blocker_keeps_the_blocker_and_shows_the_stop() {
    for blocker in ["dependency", "review_feedback"] {
        let dir = tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        let (parent, attempt, _revision, exec_id) = conflict_revision_fixture(&db, Some(blocker)).await;
        let exec = db.get_execution(&exec_id).unwrap();
        let diagnostic = "cube will not pick a side with unique content; --allow-backwards";
        let coordinator = Arc::new(
            ExecutionCoordinator::new(
                db.clone(),
                WorkerPool::new(1),
                Arc::new(FakeCubeClient {
                    goto_cube_error: Some(diagnostic.into()),
                    ..Default::default()
                }),
                Arc::new(FakeExecutionRunner::default()),
            )
            .with_pre_start_retry_delays(Vec::new()),
        );
        let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
        assert!(
            coordinator
                .schedule_execution_for_test(&exec, &worker, DispatchAdmission::Queued)
                .await
                .is_err()
        );
        assert!(boss_engine_runtime::work::conflict_workspace_failed(
            &db.get_conflict_resolution(&attempt).unwrap().unwrap()
        ));
        let WorkItem::Chore(task) = db.get_work_item(&parent).unwrap() else {
            panic!()
        };
        assert_eq!(
            task.blocked_reason.as_deref(),
            Some(blocker),
            "the foreign blocker is kept"
        );
        // The card renders the open conflict-stop attention for these kinds.
        let items = db.list_attention_items_for_work_item(&parent).unwrap();
        let stop: Vec<_> = items
            .iter()
            .filter(|item| {
                item.kind == boss_engine_runtime::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND
                    && item.status == "open"
            })
            .collect();
        assert_eq!(stop.len(), 1, "{blocker}: {items:?}");
        assert!(stop[0].body_markdown.contains(diagnostic));
    }
}

#[tokio::test]
async fn lease_stage_cube_error_retries_and_fails_the_attempt_only_when_retries_are_exhausted() {
    preparation_retries_until_exhausted(PreparationFailure::Lease).await;
}

#[tokio::test]
async fn retryable_goto_envelope_retries_before_stopping_the_attempt() {
    preparation_retries_until_exhausted(PreparationFailure::RetryableGoto).await;
}

#[tokio::test]
async fn unclassified_goto_envelope_retries_before_stopping_the_attempt() {
    preparation_retries_until_exhausted(PreparationFailure::UnclassifiedGoto).await;
}

enum PreparationFailure {
    Lease,
    RetryableGoto,
    UnclassifiedGoto,
}

async fn preparation_retries_until_exhausted(kind: PreparationFailure) {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let (parent, attempt, _revision, exec_id) = conflict_revision_fixture(&db, None).await;
    let exec = db.get_execution(&exec_id).unwrap();
    let cube = Arc::new(match kind {
        PreparationFailure::Lease => FakeCubeClient {
            fail_lease_with_cube_cli_error: true,
            ..Default::default()
        },
        PreparationFailure::RetryableGoto => FakeCubeClient {
            goto_cube_error: Some(
                r#"{"error":"maintenance busy","error_kind":"maintenance_busy","retryable":true}"#.into(),
            ),
            ..Default::default()
        },
        PreparationFailure::UnclassifiedGoto => FakeCubeClient {
            goto_cube_error: Some(r#"{"error":"failed to resolve PR 42 in owner/repo: gh: connection reset"}"#.into()),
            goto_cube_exit_code: Some(2),
            ..Default::default()
        },
    });
    let build = |delays: Vec<Duration>| {
        Arc::new(
            ExecutionCoordinator::new(
                db.clone(),
                WorkerPool::new(1),
                cube.clone(),
                Arc::new(FakeExecutionRunner::default()),
            )
            .with_pre_start_retry_delays(delays),
        )
    };
    // One retry is available: the first lease failure is not terminal.
    let coordinator = build(vec![Duration::from_secs(60)]);
    let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
    let _ = coordinator
        .schedule_execution_for_test(&exec, &worker, DispatchAdmission::Queued)
        .await;
    let retried = db.get_execution(&exec.id).unwrap();
    assert_ne!(
        retried.status,
        ExecutionStatus::Failed,
        "the first lease failure is retried"
    );
    let row = db.get_conflict_resolution(&attempt).unwrap().unwrap();
    assert!(
        !boss_engine_runtime::work::conflict_workspace_failed(&row),
        "attempt is not failed: {row:?}"
    );
    assert!(db.list_attention_items_for_work_item(&parent).unwrap().is_empty());

    // The retry budget is spent: the same failure now fails the attempt.
    let coordinator = build(Vec::new());
    let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
    let _ = coordinator
        .schedule_execution_for_test(&retried, &worker, DispatchAdmission::Queued)
        .await;
    assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Failed);
    let row = db.get_conflict_resolution(&attempt).unwrap().unwrap();
    assert!(boss_engine_runtime::work::conflict_workspace_failed(&row), "{row:?}");
}

/// A typed lease failure on the first attempt is transient: the retry policy
/// reschedules it, the attempt stays live with no stop raised, and the retry
/// starts the conflict worker normally.
#[tokio::test]
async fn transient_lease_failure_then_success_starts_the_conflict_worker() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let (parent, attempt, _revision, exec_id) = conflict_revision_fixture(&db, None).await;
    let exec = db.get_execution(&exec_id).unwrap();
    let cube = Arc::new(FakeCubeClient {
        fail_first_n_cube_cli_leases: 1,
        ..Default::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube,
            Arc::new(FakeExecutionRunner {
                pending: true,
                ..Default::default()
            }),
        )
        .with_pre_start_retry_delays(vec![Duration::from_millis(5), Duration::from_millis(5)]),
    );
    let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
    let _ = coordinator
        .schedule_execution_for_test(&exec, &worker, DispatchAdmission::Queued)
        .await;
    let row = db.get_conflict_resolution(&attempt).unwrap().unwrap();
    assert!(!boss_engine_runtime::work::conflict_workspace_failed(&row), "{row:?}");
    assert!(db.list_attention_items_for_work_item(&parent).unwrap().is_empty());

    assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Running);
    let row = db.get_conflict_resolution(&attempt).unwrap().unwrap();
    assert!(matches!(row.status.as_str(), "pending" | "running"), "{row:?}");
    assert!(db.list_attention_items_for_work_item(&parent).unwrap().is_empty());
}

/// The host that refused the attempt is the host of the *latest* scheduling
/// attempt. A retry that lands locally after an earlier selection recorded a
/// remote host must not leave the stale remote host on the attempt, or
/// recovery would probe a host that did not refuse it.
#[tokio::test]
async fn refusal_after_a_retry_moves_hosts_is_attributed_to_the_latest_host() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let (parent, attempt, _revision, exec_id) = conflict_revision_fixture(&db, None).await;
    db.record_pre_start_host(&exec_id, "remote-1").unwrap();
    let exec = db.get_execution(&exec_id).unwrap();
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient {
                goto_cube_error: Some("cube will not pick a side with unique content".into()),
                ..Default::default()
            }),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(Vec::new()),
    );
    let worker = coordinator.worker_pool().claim_worker(&exec.id, None).await.unwrap();
    assert!(
        coordinator
            .schedule_execution_for_test(&exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert!(boss_engine_runtime::work::conflict_workspace_failed(
        &db.get_conflict_resolution(&attempt).unwrap().unwrap()
    ));
    assert_eq!(db.execution_host_id(&exec.id).unwrap().as_deref(), Some("local"));
    assert_eq!(
        db.conflict_workspace_failure_host(&attempt).unwrap(),
        None,
        "a local refusal is probed locally, not on the stale first host: {parent}"
    );
}
