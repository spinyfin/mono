use super::*;

async fn fail_lease(db: Arc<WorkDb>, execution: &WorkExecution) {
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db,
            WorkerPool::new(1),
            Arc::new(FakeCubeClient {
                fail_lease: true,
                ..Default::default()
            }),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    let pool = if execution.kind == ExecutionKind::PrReview {
        coordinator.review_worker_pool()
    } else {
        coordinator.worker_pool()
    };
    let worker = pool.claim_worker(&execution.id, None).await.unwrap();
    assert!(
        coordinator
            .schedule_execution_for_test(
                execution,
                &worker,
                boss_engine_runtime::coordinator::DispatchAdmission::Queued,
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn review_leaf_lease_failure_stamps_only_a_wholly_unstarted_batch() {
    for sibling_started in [false, true] {
        let dir = tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        seed_local_claude_driver(&db);
        boss_engine_test_support::insert_host_capability(&db, "local", "driver=codex", "auto");
        let root = create_test_chore_manual(&db, create_test_product(&db).id, "review owner");
        db.update_work_item(
            &root.id,
            WorkItemPatch::builder()
                .status("in_review")
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .build(),
        )
        .unwrap();
        let executions = super::super::review_batch_dispatch::batch_at(&db, &root.id, "head");
        assert!(executions.len() > 1);
        if sibling_started {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'running', started_at = strftime('%s','now') WHERE id = ?1",
                    [&executions[1].id],
                )
                .unwrap();
        }
        fail_lease(db.clone(), &executions[0]).await;
        assert_eq!(
            db.get_execution(&executions[0].id).unwrap().status,
            ExecutionStatus::Failed
        );
        let owner = review_guide_root_card(&db, &root.id);
        assert_eq!(owner.status, TaskStatus::InReview);
        assert_eq!(owner.dispatch_failed_reason.is_some(), !sibling_started);
        if sibling_started {
            assert_eq!(
                db.get_execution(&executions[1].id).unwrap().status,
                ExecutionStatus::Running
            );
        }
    }
}

#[tokio::test]
async fn ci_lease_failure_preserves_status_and_does_not_poison_review_admission() {
    for status in ["active", "blocked", "in_review"] {
        let dir = tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        seed_local_claude_driver(&db);
        let root = create_test_chore_manual(&db, create_test_product(&db).id, "CI owner");
        db.update_work_item(
            &root.id,
            WorkItemPatch::builder()
                .status(status)
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .build(),
        )
        .unwrap();
        if status == "blocked" {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET blocked_reason = 'ci_failure' WHERE id = ?1",
                    [&root.id],
                )
                .unwrap();
        }
        let ci = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(root.id.clone())
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        fail_lease(db.clone(), &ci).await;
        assert_eq!(db.get_execution(&ci.id).unwrap().status, ExecutionStatus::Failed);
        let owner = review_guide_root_card(&db, &root.id);
        assert_eq!(owner.status.as_str(), status);
        assert_eq!(owner.dispatch_failed_reason.is_some(), status == "active");
        if status == "blocked" {
            db.create_attention_item(
                boss_protocol::CreateAttentionItemInput::builder()
                    .work_item_id(root.id.clone())
                    .kind("pr_review_admission_deferred")
                    .title("Review waiting")
                    .body_markdown("Capture the fixed PR head")
                    .build(),
            )
            .unwrap();
            db.update_work_item(&root.id, WorkItemPatch::builder().status("in_review").build())
                .unwrap();
            assert!(
                db.list_tasks_awaiting_pre_merge_review_admission()
                    .unwrap()
                    .iter()
                    .any(|candidate| candidate.cycle_root_id == root.id)
            );
        }
    }
}
