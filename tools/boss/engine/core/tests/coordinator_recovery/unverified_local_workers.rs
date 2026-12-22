//! Coordinator-level tests proving local dispatch works immediately after
//! startup recovers an interrupted local spawn or clears a legacy stored hold
//! on upgrade.

use super::helpers::*;

use boss_engine_recovery::execution_bookmark::LocalJj;
use boss_engine_runtime::run_reconcile::RunReconcileVerdict;
use boss_engine_runtime::unverified_local_workers::classify_unverified_local_workers;
use boss_engine_runtime::workspace_lease_release::{EmptyOccupancy, Occupancy, WorkspaceOccupancy};
use boss_engine_test_git::jj::JjRepo;
use boss_work_db::INTERRUPTED_SPAWN_REASON;

/// Real preserved work restored into a second lease, with dispatch cut off
/// after recording its run and before recording any worker identity.
struct InterruptedResume {
    _dir: tempfile::TempDir,
    repo: JjRepo,
    db: Arc<WorkDb>,
    cube: Arc<FakeCubeClient>,
    execution: WorkExecution,
}

impl InterruptedResume {
    async fn new() -> Self {
        let dir = tempdir().unwrap();
        let repo = JjRepo::with_origin(dir.path());
        JjRepo::run(
            &repo.repo,
            &[
                "workspace",
                "add",
                "--name",
                "next",
                dir.path().join("next").to_str().unwrap(),
            ],
        );
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        seed_local_claude_driver(&db);
        let product = create_test_product(&db);
        let chore = create_test_chore_manual(&db, product.id.clone(), "Recover interrupted resume");
        db.reconcile_product_executions(&product.id).unwrap();
        let first = request_manual_execution(&db, &chore.id);
        db.start_execution_run(
            &first.id,
            "worker-1",
            "mono",
            "lease-first",
            "worker",
            repo.worker.to_str().unwrap(),
        )
        .unwrap();
        let record = boss_engine_recovery_fixtures::create(&LocalJj, &repo.worker, &first.id, "local")
            .await
            .unwrap();
        db.record_execution_bookmark(&record).unwrap();
        std::fs::write(repo.worker.join("fix"), "preserved original work\n").unwrap();
        preserve_work(&db, &first.id, &repo.worker).await;
        let first = db.mark_execution_orphaned(&first.id, "previous worker exited").unwrap();
        assert!(db.claim_execution_workspace_release(&first.id, "lease-first").unwrap());
        db.finish_execution_workspace_release(&first).unwrap();

        let cube = Arc::new(
            FakeCubeClient {
                workspace_root: Some(dir.path().to_path_buf()),
                real_bookmarks: true,
                position_real_workspace: true,
                ..FakeCubeClient::default()
            }
            .with_next_workspace_id("next")
            .with_recovery_repo(),
        );
        let coordinator = ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        );
        let execution = db
            .request_execution(RequestExecutionInput::builder().work_item_id(&chore.id).build())
            .unwrap();
        let lease = CubeWorkspaceLease {
            lease_id: "lease-interrupted".into(),
            workspace_id: "replacement".into(),
            workspace_path: repo.replacement.clone(),
            dirty_verified: None,
        };
        let recovered = coordinator
            .recover_execution_bookmark_for_test(&execution, &lease, &coordinator.host_adapter(), "mono", None, None)
            .await
            .unwrap()
            .expect("the interrupted spawn must first restore its predecessor");
        assert_eq!(recovered.predecessor, first.id);
        assert!(recovered.has_work);
        assert_eq!(
            std::fs::read_to_string(repo.replacement.join("fix")).unwrap(),
            "preserved original work\n"
        );
        let record = boss_engine_recovery_fixtures::create_from(
            &LocalJj,
            &repo.replacement,
            &execution.id,
            "local",
            Some(&record),
            record.base_commit.as_deref(),
        )
        .await
        .unwrap();
        db.record_execution_bookmark(&record).unwrap();
        let (execution, _) = db
            .start_execution_run(
                &execution.id,
                "worker-1",
                "mono",
                &lease.lease_id,
                &lease.workspace_id,
                repo.replacement.to_str().unwrap(),
            )
            .unwrap();
        db.record_workspace_lease_generation(&execution.id, &lease.lease_id, 1)
            .unwrap();
        cube.active_leases.lock().await.push(
            CubeWorkspaceStatus::builder()
                .workspace_id(&lease.workspace_id)
                .workspace_path(repo.replacement.clone())
                .state("leased")
                .lease_id(&lease.lease_id)
                .lease_generation(1)
                .build(),
        );
        // An unsnapshotted edit proves teardown reads the interrupted lease,
        // rather than falling back to the earlier preserved bookmark.
        std::fs::write(repo.replacement.join("during-spawn"), "keep this too\n").unwrap();
        Self {
            _dir: dir,
            repo,
            db,
            cube,
            execution,
        }
    }

    async fn startup(&self, occupancy: &dyn WorkspaceOccupancy) {
        let report = classify_unverified_local_workers(&self.db).unwrap();
        assert_eq!(
            report.interrupted_execution_ids.as_slice(),
            std::slice::from_ref(&self.execution.id)
        );
        let reaped = report
            .reap(
                &self.db,
                &self.execution.id,
                &RunReconcileVerdict::Dead,
                self.cube.as_ref(),
                Some(occupancy),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reaped.status, ExecutionStatus::Orphaned);
        assert_eq!(reaped.last_error.as_deref(), Some(INTERRUPTED_SPAWN_REASON));
    }

    fn successor(&self) -> WorkExecution {
        self.db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(&self.execution.work_item_id)
                    .build(),
            )
            .unwrap()
    }

    fn coordinator(&self, runner: Arc<FakeExecutionRunner>) -> Arc<ExecutionCoordinator> {
        Arc::new(ExecutionCoordinator::new(
            self.db.clone(),
            WorkerPool::new(1),
            self.cube.clone(),
            runner,
        ))
    }
}

#[tokio::test]
async fn interrupted_resume_preserves_and_releases_before_the_next_worker_starts() {
    for already_orphaned in [false, true] {
        for manually_released in [false, true] {
            let s = InterruptedResume::new().await;
            if already_orphaned {
                // Older startup (or a second crash) wrote only the orphan row.
                s.db.reap_interrupted_local_spawn(&s.execution.id).unwrap();
            }
            if manually_released {
                s.cube.active_leases.lock().await.clear();
                s.cube.list_workspaces_response.lock().await.push(
                    CubeWorkspaceStatus::builder()
                        .workspace_id("replacement")
                        .workspace_path(s.repo.replacement.clone())
                        .state("free")
                        .lease_generation(1)
                        .build(),
                );
                // Cube release alone leaves the engine recovery fence intact.
                assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_some());
            }
            s.startup(&EmptyOccupancy).await;
            assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_none());
            let tip =
                s.db.preserved_tip(&s.execution.id)
                    .unwrap()
                    .expect("interrupted run must have its own preserved tip");
            assert!(s.cube.force_release_calls.lock().await.is_empty());
            assert_eq!(s.cube.release_calls.lock().await.len(), usize::from(!manually_released));
            assert!(
                classify_unverified_local_workers(&s.db)
                    .unwrap()
                    .interrupted_execution_ids
                    .is_empty()
            );
            let successor = s.successor();
            assert!(s.db.recovery_predecessor_holding_lease(&successor).unwrap().is_none());
            let runner = Arc::new(FakeExecutionRunner {
                pending: true,
                ..FakeExecutionRunner::default()
            });
            let coordinator = s.coordinator(runner.clone());
            let drain = coordinator.drain_ready_queue_for_test().await;
            tokio::time::timeout(Duration::from_secs(30), async {
                while !runner
                    .calls
                    .lock()
                    .await
                    .iter()
                    .any(|(_, id, _, _)| id == &successor.id)
                {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "successor did not start: {:?}; drain: {drain:?}",
                    s.db.get_execution(&successor.id).unwrap()
                )
            });
            assert_eq!(
                s.db.get_execution(&successor.id).unwrap().status,
                ExecutionStatus::Running
            );
            assert_eq!(
                std::fs::read_to_string(s._dir.path().join("next/fix")).unwrap(),
                "preserved original work\n"
            );
            assert_eq!(
                std::fs::read_to_string(s._dir.path().join("next/during-spawn")).unwrap(),
                "keep this too\n"
            );
            assert_eq!(s.db.preserved_tip(&s.execution.id).unwrap(), Some(tip));
        }
    }
}

struct FixedOccupancy(Occupancy);

impl WorkspaceOccupancy for FixedOccupancy {
    fn occupancy(&self, _: &Path) -> Occupancy {
        self.0
    }
}

#[tokio::test]
async fn interrupted_resume_keeps_the_successor_held_until_workspace_occupancy_clears() {
    for occupancy in [Occupancy::Occupied, Occupancy::Unknown] {
        let s = InterruptedResume::new().await;
        s.startup(&FixedOccupancy(occupancy)).await;
        assert!(s.db.preserved_tip(&s.execution.id).unwrap().is_none());
        assert!(s.cube.release_calls.lock().await.is_empty());
        let successor = s.successor();
        assert_eq!(
            s.db.recovery_predecessor_holding_lease(&successor).unwrap().unwrap().id,
            s.execution.id
        );
        // Only startup's fresh empty-occupancy evidence permits preservation.
        s.startup(&EmptyOccupancy).await;
        assert!(s.db.preserved_tip(&s.execution.id).unwrap().is_some());
        assert!(s.db.recovery_predecessor_holding_lease(&successor).unwrap().is_none());
    }
}

/// After startup classifies an interrupted local spawn (no tmux identity, no
/// pid) and a protected unverified worker (no tmux identity, live pid) and
/// reaps the interrupted one, an unrelated task validates `"local"`, is placed
/// on host `"local"`, and invokes the runner.
#[tokio::test]
async fn unrelated_task_launches_on_local_after_interrupted_and_protected_unverified_workers() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);

    let interrupted_chore = create_test_chore(&db, product.id.clone(), "Interrupted local spawn");
    let interrupted = create_old_execution(&db, &interrupted_chore.id);
    db.start_execution_run(&interrupted, "worker-1", "repo", "lease-int", "ws-int", "/tmp/ws-int")
        .unwrap();

    let live_chore = create_test_chore(&db, product.id.clone(), "Live unverified local worker");
    let live = create_old_execution(&db, &live_chore.id);
    db.start_execution_run(&live, "worker-2", "repo", "lease-live", "ws-live", "/tmp/ws-live")
        .unwrap();
    db.set_run_shell_pid_for_execution(&live, i64::from(std::process::id()))
        .unwrap();

    let report = classify_unverified_local_workers(&db).unwrap();
    assert_eq!(report.interrupted_execution_ids, vec![interrupted.clone()]);
    assert_eq!(report.protected_execution_ids, vec![live.clone()]);

    let reaped = report
        .reap(
            &db,
            &interrupted,
            &RunReconcileVerdict::Dead,
            &FakeCubeClient::default(),
            Some(&boss_engine_runtime::workspace_lease_release::EmptyOccupancy),
        )
        .await
        .unwrap()
        .expect("interrupted spawn must be reaped");
    assert_eq!(reaped.status, ExecutionStatus::Orphaned);
    assert_eq!(reaped.last_error.as_deref(), Some(INTERRUPTED_SPAWN_REASON));
    assert_eq!(db.get_execution(&live).unwrap().status, ExecutionStatus::Running);

    let unrelated = create_test_chore(&db, product.id, "Unrelated work");
    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        cube.clone(),
        runner.clone(),
    ));

    coordinator
        .validate_requested_host_for_test(&unrelated.id, "local")
        .expect("local host must be eligible after unverified-worker recovery");

    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(unrelated.id.clone())
                .build(),
        )
        .unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let calls = runner.calls.lock().await;
    assert_eq!(calls.len(), 1, "runner must be invoked for the unrelated local task");
    assert_eq!(calls[0].1, execution.id);
    let host_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT host_id FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
            [&execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(host_id, "local");
}

/// After upgrading a database that had a stored legacy
/// `local_worker_startup_quarantine` hold and open attention item, the
/// migration clears both and an unrelated task validates `"local"`, is placed
/// on host `"local"`, and invokes the runner.
#[tokio::test]
async fn unrelated_task_launches_on_local_after_legacy_hold_migration() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let product_id;
    {
        let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
        let product = create_test_product(&db);
        product_id = product.id.clone();
        let held = create_test_chore(&db, product.id, "Previously held task");
        db.set_metadata(
            "local_worker_startup_quarantine",
            &serde_json::json!({"executions": {"exec_historical": held.id}, "scan_error": null}).to_string(),
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attention_items
                     (id, execution_id, work_item_id, kind, status, title, body_markdown, created_at)
                 VALUES ('attn_hold', NULL, ?1, 'local_worker_startup_quarantine', 'open', 'held', 'held', '2026-01-01T00:00:00Z')",
                [&held.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20261130_1700_clear_local_dispatch_hold'",
                [],
            )
            .unwrap();
    }

    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(db_path).unwrap());
    assert_eq!(db.get_metadata("local_worker_startup_quarantine").unwrap(), None);
    let attention_status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM work_attention_items WHERE id = 'attn_hold'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attention_status, "resolved");

    seed_local_claude_driver(&db);
    let unrelated = create_test_chore(&db, product_id, "Unrelated post-migration work");
    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        cube.clone(),
        runner.clone(),
    ));

    coordinator
        .validate_requested_host_for_test(&unrelated.id, "local")
        .expect("local host must be eligible after the legacy-hold migration");

    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(unrelated.id.clone())
                .build(),
        )
        .unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let calls = runner.calls.lock().await;
    assert!(
        calls.iter().any(|call| call.1 == execution.id),
        "runner must be invoked for the unrelated task after the legacy-hold migration, got {calls:?}"
    );
    let host_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT host_id FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
            [&execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(host_id, "local");
}

mod clear_predecessor;
