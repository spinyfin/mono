use super::helpers::*;

struct LaunchRunner {
    inner: FakeExecutionRunner,
    proof: bool,
}

#[async_trait]
impl ExecutionRunner for LaunchRunner {
    async fn run_execution(
        &self,
        worker: &str,
        execution: &WorkExecution,
        item: &WorkItem,
        workspace: &Path,
        change: Option<&str>,
    ) -> Result<RunOutcome> {
        self.inner
            .run_execution(worker, execution, item, workspace, change)
            .await
            .map_err(|error| {
                if self.proof {
                    error.context(boss_execution_contracts::BriefNotAttempted)
                } else {
                    error
                }
            })
    }
}

struct Fixture {
    db: Arc<WorkDb>,
    runner: Arc<LaunchRunner>,
    coordinator: Arc<ExecutionCoordinator>,
    execution_id: String,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(failures: usize, delays: Vec<Duration>, proof: bool, enabled: bool) -> Self {
        let dir = tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        seed_local_claude_driver(&db);
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Launch recovery");
        db.reconcile_product_executions(&product.id).unwrap();
        let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
        let runner = Arc::new(LaunchRunner {
            inner: FakeExecutionRunner {
                fail_remaining: AtomicUsize::new(failures),
                wait_state: Some(RunWaitState::WaitingHuman),
                ..Default::default()
            },
            proof,
        });
        let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
        let mut coordinator = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner.clone())
            .with_pre_start_retry_delays(delays);
        coordinator.set_pre_brief_launch_retry(Arc::new(move || enabled));
        Self {
            db,
            runner,
            coordinator: Arc::new(coordinator),
            execution_id,
            _dir: dir,
        }
    }

    async fn start_and_wait(&self, status: ExecutionStatus) {
        self.coordinator.kick();
        if status == ExecutionStatus::Ready {
            tokio::time::timeout(Duration::from_secs(30), async {
                while self
                    .db
                    .get_execution(&self.execution_id)
                    .unwrap()
                    .pre_start_failure_count
                    == 0
                {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        wait_for_execution_status(&self.db, &self.execution_id, status).await;
    }

    fn expire_backoff(&self) {
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET dispatch_not_before = '0' WHERE id = ?1",
                [&self.execution_id],
            )
            .unwrap();
    }
}

#[tokio::test]
async fn pre_brief_retry_recovers_without_rearming_autostart() {
    let f = Fixture::new(1, vec![Duration::ZERO], true, true);
    f.start_and_wait(ExecutionStatus::WaitingHuman).await;
    assert_eq!(f.runner.inner.calls.lock().await.len(), 2);
    assert_eq!(f.db.get_execution(&f.execution_id).unwrap().pre_start_failure_count, 1);
    assert!(
        !f.db
            .list_attention_items(&f.execution_id)
            .unwrap()
            .iter()
            .any(|a| a.kind == "pane_spawn_failed")
    );
}

#[tokio::test]
async fn pre_brief_retry_stops_at_limit_with_visible_reason() {
    let f = Fixture::new(10, vec![Duration::ZERO, Duration::ZERO], true, true);
    f.start_and_wait(ExecutionStatus::Failed).await;
    assert_eq!(f.runner.inner.calls.lock().await.len(), 3);
    let execution = f.db.get_execution(&f.execution_id).unwrap();
    assert_eq!(execution.pre_start_failure_count, 3);
    assert!(
        execution
            .last_error
            .unwrap()
            .contains("retry limit reached after 3 attempts")
    );
    assert!(
        f.db.list_attention_items(&f.execution_id)
            .unwrap()
            .iter()
            .any(|a| a.body_markdown.contains("retry limit reached after 3 attempts"))
    );
}

#[tokio::test]
async fn pre_brief_retry_requires_positive_proof_and_enabled_switch() {
    for (proof, enabled) in [(false, true), (true, false)] {
        let f = Fixture::new(10, vec![Duration::ZERO], proof, enabled);
        f.start_and_wait(ExecutionStatus::Failed).await;
        assert_eq!(f.runner.inner.calls.lock().await.len(), 1);
    }
}

#[tokio::test]
async fn pre_brief_retry_preserves_backoff_and_dispatch_pause() {
    let f = Fixture::new(1, vec![Duration::from_secs(3600)], true, true);
    f.start_and_wait(ExecutionStatus::Ready).await;
    let execution = f.db.get_execution(&f.execution_id).unwrap();
    assert_eq!(execution.pre_start_failure_count, 1);
    assert!(
        execution.dispatch_not_before.unwrap().parse::<i64>().unwrap()
            > boss_engine_utils::epoch_time::now_epoch_secs()
    );
    f.coordinator.drain_ready_queue_for_test().await;
    assert_eq!(f.runner.inner.calls.lock().await.len(), 1);
    f.coordinator.pause_dispatch(
        0,
        DispatchPauseOrigin::Operator,
        PauseReason::new("maintenance").unwrap(),
    );
    f.expire_backoff();
    f.coordinator.drain_ready_queue_for_test().await;
    assert_eq!(f.runner.inner.calls.lock().await.len(), 1);
    assert_eq!(
        f.db.get_execution(&f.execution_id).unwrap().status,
        ExecutionStatus::Ready
    );
}

#[tokio::test]
async fn pre_brief_retry_does_not_override_a_person_returning_item_to_backlog() {
    let f = Fixture::new(1, vec![Duration::from_secs(3600)], true, true);
    f.start_and_wait(ExecutionStatus::Ready).await;
    let execution = f.db.get_execution(&f.execution_id).unwrap();
    f.db.update_work_item(
        &execution.work_item_id,
        WorkItemPatch {
            status: Some("todo".into()),
            ..Default::default()
        },
    )
    .unwrap();
    f.expire_backoff();
    f.coordinator.drain_ready_queue_for_test().await;
    assert_eq!(f.runner.inner.calls.lock().await.len(), 1);
}

/// A runner whose first launch goes through the real `PaneSpawnRunner` and
/// fails in workspace provisioning, then succeeds. The production runner
/// attaches the retry marker; nothing here fabricates it.
struct RealProvisioningFailureRunner {
    real: Arc<boss_engine_runtime::runner::PaneSpawnRunner>,
    recovered: FakeExecutionRunner,
    calls: std::sync::atomic::AtomicUsize,
    first_error: std::sync::Mutex<Option<String>>,
}

#[async_trait]
impl ExecutionRunner for RealProvisioningFailureRunner {
    async fn run_execution(
        &self,
        worker_id: &str,
        execution: &WorkExecution,
        item: &WorkItem,
        workspace: &Path,
        change: Option<&str>,
    ) -> Result<RunOutcome> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let result = self
                .real
                .run_execution(worker_id, execution, item, workspace, change)
                .await;
            if let Err(error) = &result {
                *self.first_error.lock().unwrap() = Some(format!("{error:#}"));
            }
            result
        } else {
            self.recovered
                .run_execution(worker_id, execution, item, workspace, change)
                .await
        }
    }
}

struct UnusedSpawner {
    registry: boss_engine_runtime::worker_registry::WorkerRegistry,
}

#[async_trait]
impl boss_engine_runtime::spawn_flow::WorkerSpawner for UnusedSpawner {
    async fn send_to_app_request(
        &self,
        _request: boss_engine_runtime::protocol::EngineToAppRequest,
        _timeout: Duration,
    ) -> Result<boss_engine_runtime::protocol::EngineToAppResponse, boss_execution_contracts::SendToAppError> {
        unreachable!("a provisioning failure must happen before the app is contacted")
    }

    fn worker_registry(&self) -> &boss_engine_runtime::worker_registry::WorkerRegistry {
        &self.registry
    }
}

#[tokio::test]
async fn pre_brief_retry_from_real_runner_provisioning_failure_recovers_without_rearming_autostart() {
    use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Real provisioning recovery");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();

    let cfg = Arc::new(RuntimeConfig::from_parts(
        WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(dir.path().join("boss.db"))
            .events_socket_path(dir.path().join("engine-state/events.sock"))
            .frontend_socket_path(dir.path().join("engine.sock"))
            .control_token_path(dir.path().join("engine-control.token"))
            .build(),
        None,
    ));
    let flags = Arc::new(boss_engine_runtime::feature_flags::FeatureFlagsStore::new(
        dir.path().join("feature-flags.toml"),
    ));
    let real = Arc::new(boss_engine_runtime::runner::PaneSpawnRunner::new(
        cfg,
        db.clone(),
        flags,
    ));
    let spawner = Arc::new(UnusedSpawner {
        registry: boss_engine_runtime::worker_registry::WorkerRegistry::new(),
    });
    real.set_server_state(
        Arc::downgrade(&spawner) as std::sync::Weak<dyn boss_engine_runtime::spawn_flow::WorkerSpawner>
    );

    let runner = Arc::new(RealProvisioningFailureRunner {
        real,
        recovered: FakeExecutionRunner {
            wait_state: Some(RunWaitState::WaitingHuman),
            ..Default::default()
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
        first_error: std::sync::Mutex::new(None),
    });
    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let mut coordinator = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner.clone())
        .with_pre_start_retry_delays(vec![Duration::ZERO]);
    coordinator.set_pre_brief_launch_retry(Arc::new(|| true));
    let coordinator = Arc::new(coordinator);

    // The leased workspace's `.claude` is a regular file, so Claude's real
    // provisioning cannot create its config directory. Nothing has launched.
    let workspace = dir.path().join("worker");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join(".claude"), "not a directory").unwrap();

    coordinator.kick();
    wait_for_execution_status(&db, &execution_id, ExecutionStatus::WaitingHuman).await;

    assert_eq!(runner.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let first_error = runner.first_error.lock().unwrap().clone().unwrap();
    assert!(
        first_error.contains("provisioning workspace"),
        "first attempt must fail in real provisioning, got: {first_error}"
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.pre_start_failure_count, 1);
    assert!(
        !db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|a| a.kind == "pane_spawn_failed")
    );
}
