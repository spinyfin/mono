//! Core dispatch mechanics: remote-transcript reads, host selection and
//! pinning, the interactive concurrency cap, the cold-repo probe, and
//! slot/agent-id stamping plus worker release.
//!
//! Shared fixtures live in [`super::helpers`].

use super::helpers::*;
use boss_work_db_fixtures::WorkDbFixtures;

#[tokio::test]
async fn read_remote_transcript_tail_local_returns_none_and_unknown_host_errors() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
    ));

    // "local" short-circuits to None so the RPC reads the local fs.
    assert_eq!(
        coordinator
            .read_remote_transcript_tail("local", "/whatever.jsonl", 1024)
            .await
            .unwrap(),
        None,
    );

    // An unknown host is a hard error (the run referenced a host that
    // is no longer registered) rather than a silent empty read.
    let err = coordinator
        .read_remote_transcript_tail("ghost", "/whatever.jsonl", 1024)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("ghost"), "got: {err}");
}

#[tokio::test]
async fn schedules_ready_execution_into_running_run() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        runner.clone(),
    ));
    coordinator.kick();
    wait_for_execution_status(
        db.as_ref(),
        &db.list_executions(Some(&chore.id)).unwrap()[0].id,
        ExecutionStatus::Running,
    )
    .await;

    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(execution.status, ExecutionStatus::Running);
    assert_eq!(execution.cube_repo_id.as_deref(), Some("mono"));
    assert_eq!(execution.cube_lease_id.as_deref(), Some("lease-1"));
    let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(run.agent_id, "worker-1");
    assert_eq!(run.status, "active");
    assert_eq!(coordinator.worker_pool().idle_count().await, 0);
    assert_eq!(cube.ensure_calls.lock().await.len(), 1);
    assert_eq!(cube.lease_calls.lock().await.len(), 1);
    assert_eq!(cube.create_calls.lock().await.len(), 1);
    assert_eq!(runner.calls.lock().await.len(), 1);
    assert_eq!(runner.calls.lock().await[0].3.as_deref(), Some("chg-1"));
}

/// Asserts that the normal-completion termination path invokes driver
/// teardown exactly once — not zero times, not once per retry — driven
/// through the real `coordinator.kick()` pipeline (dispatch →
/// `run_execution` → `record_run_completion`) rather than by calling
/// the private method directly, so this also exercises the real call
/// site.
#[tokio::test]
async fn record_run_completion_tears_down_driver_workspace_on_terminal_outcome() {
    boss_engine_runtime::driver_teardown::test_hooks::reset();

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        wait_state: Some(RunWaitState::Terminal),
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        runner.clone(),
    ));
    coordinator.kick();
    wait_for_execution_status(
        db.as_ref(),
        &db.list_executions(Some(&chore.id)).unwrap()[0].id,
        ExecutionStatus::Completed,
    )
    .await;

    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
    assert_eq!(
        boss_engine_runtime::driver_teardown::test_hooks::count(),
        1,
        "driver teardown must fire exactly once on the normal-completion termination path",
    );
}

/// Host-adapter provider that records every host the dispatch loop
/// asks it to build an adapter for, then returns a single fixed inner
/// adapter. Lets a routing test assert *which* host was selected
/// without standing up a full SSH-remote adapter double — the inner
/// adapter still drives the FakeCubeClient-backed lease/change/spawn.
pub(super) struct RecordingHostAdapterProvider {
    inner: Arc<dyn HostAdapter>,
    requested: Mutex<Vec<String>>,
}

impl RecordingHostAdapterProvider {
    pub(super) fn new(inner: Arc<dyn HostAdapter>) -> Self {
        Self {
            inner,
            requested: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl HostAdapterProvider for RecordingHostAdapterProvider {
    async fn adapter_for(&self, host: &Host) -> Result<Arc<dyn HostAdapter>> {
        self.requested.lock().await.push(host.id.clone());
        Ok(Arc::clone(&self.inner))
    }
}

/// PR3 routing: an execution pinned to a registered remote host is
/// dispatched through that host's adapter (the dispatch loop asks the
/// provider for `zakalwe`, not `local`) and the run is attributed to
/// the pinned host via `work_runs.host_id`.
#[tokio::test]
async fn pinned_execution_routes_to_remote_host_and_persists_host_id() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    // Register a remote host with spare slots so it survives the
    // free-slots gate.
    db.add_host("zakalwe", "user@zakalwe", 2, &[]).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Pinned cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    // Pin the ready execution to the remote host.
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    db.set_execution_pinned_host(&execution.id, Some("zakalwe")).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator_inner = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone());
    let provider = Arc::new(RecordingHostAdapterProvider {
        inner: coordinator_inner.host_adapter(),
        requested: Mutex::new(Vec::new()),
    });
    coordinator_inner.set_host_adapter_provider(provider.clone());
    let coordinator = Arc::new(coordinator_inner);

    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    // The dispatch loop resolved the adapter for the pinned host —
    // and never for `local`.
    let requested = provider.requested.lock().await.clone();
    assert!(
        requested.iter().any(|h| h == "zakalwe"),
        "expected the provider to be asked for the pinned host, got {requested:?}",
    );
    assert!(
        !requested.iter().any(|h| h == "local"),
        "pinned execution must not route through local, got {requested:?}",
    );

    // The run is attributed to the pinned host.
    let run_ids = db.active_run_ids_for_execution(&execution.id).unwrap();
    assert_eq!(run_ids.len(), 1, "exactly one active run expected");
    assert_eq!(
        db.run_host(&run_ids[0]).unwrap().as_deref(),
        Some("zakalwe"),
        "work_runs.host_id must record the selected host",
    );
}

/// An explicit host request validates before creating a row and routes only
/// that dispatch without modifying the durable execution pin.
#[tokio::test]
async fn requested_host_routes_one_dispatch_and_refuses_without_queueing() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 1, &[]).unwrap();
    boss_engine_test_support::insert_host_capability(&db, "zakalwe", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Remote cleanup");

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator_inner = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner);
    let provider = Arc::new(RecordingHostAdapterProvider {
        inner: coordinator_inner.host_adapter(),
        requested: Mutex::new(Vec::new()),
    });
    coordinator_inner.set_host_adapter_provider(provider.clone());
    let coordinator = Arc::new(coordinator_inner);

    let execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .requested_host_id("zakalwe")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap();
    assert!(db.execution_pinned_host(&execution.id).unwrap().is_none());
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;
    assert!(provider.requested.lock().await.iter().any(|host| host == "zakalwe"));
    assert!(db.execution_pinned_host(&execution.id).unwrap().is_none());

    let saturated = create_test_chore(&db, product.id.clone(), "Saturated remote");
    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(saturated.id.clone())
                .requested_host_id("zakalwe")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap_err();
    assert!(err.to_string().contains("no free slot"), "got: {err}");
    assert!(db.list_executions(Some(&saturated.id)).unwrap().is_empty());

    let local = create_test_chore(&db, product.id.clone(), "Local remains pool-managed");
    let local_execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(local.id.clone())
                .requested_host_id("local")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap();
    assert_eq!(local_execution.status, ExecutionStatus::Ready);

    let live_states = Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new());
    live_states.register_spawn(1, &execution.id, "test", 1, None);
    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .requested_host_id("local")
                .build(),
            live_states,
        )
        .unwrap_err();
    assert!(err.to_string().contains("already has a live execution"), "got: {err}");
    assert!(db.execution_pinned_host(&execution.id).unwrap().is_none());

    db.add_host("disabled", "user@disabled", 1, &[]).unwrap();
    db.set_host_enabled("disabled", false).unwrap();
    let rejected = create_test_chore(&db, product.id.clone(), "Rejected cleanup");
    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(rejected.id.clone())
                .requested_host_id("disabled")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap_err();
    assert!(err.to_string().contains("disabled"), "got: {err}");
    assert!(db.list_executions(Some(&rejected.id)).unwrap().is_empty());

    let unknown = create_test_chore(&db, product.id, "Unknown host cleanup");
    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(unknown.id.clone())
                .requested_host_id("not-registered")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("known hosts:"), "got: {message}");
    assert!(
        message.contains("local") && message.contains("zakalwe") && message.contains("disabled"),
        "got: {message}"
    );
    assert!(db.list_executions(Some(&unknown.id)).unwrap().is_empty());
}

/// Requested-host admission must enforce the row/product driver's capability
/// before it creates an execution, rather than accepting the pin and leaving
/// scheduling to fail later with a host hold.
#[tokio::test]
async fn requested_host_rejects_missing_resolved_driver_capability() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    db.set_product_default_driver(&product.id, Some("codex")).unwrap();
    let chore = create_test_chore(&db, product.id, "Codex-only requested host");
    // Discovery ran on the requested host and found only claude.
    // `drivers-probed=true` is what makes the missing codex a definite
    // "missing driver" rather than "driver discovery has not run" — the
    // rejection under test must come from the host's own capability set.
    // Codex only launches locally, so the requested host is `local`: a
    // remote one is refused for that reason instead.
    db.replace_auto_host_capabilities("local", &["drivers-probed=true".to_owned(), "driver=claude".to_owned()])
        .unwrap();
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
    ));

    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .requested_host_id("local")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap_err();
    assert!(err.to_string().contains("local: missing driver codex"), "got: {err}");
    assert!(db.list_executions(Some(&chore.id)).unwrap().is_empty());
}

/// A friendly short id (`T<n>`) passed alongside `--host` must resolve to
/// the canonical `task_…` id before either the live-execution pre-check or
/// `validate_requested_host` runs — both look the id up directly and, on
/// the raw short form, used to silently misbehave: `validate_requested_host`
/// rejected it outright (`classify_id` only accepts typed prefixes) and the
/// live-execution pre-check's `list_executions` lookup returned an empty
/// list instead of ever finding the live row. `bossctl work start <short-id>
/// --host X` must work exactly like the canonical-id form.
#[tokio::test]
async fn requested_host_resolves_friendly_short_id() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 1, &[]).unwrap();
    boss_engine_test_support::insert_host_capability(&db, "zakalwe", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Short-id remote cleanup");
    let short_id = chore.short_id.expect("test chore must have a short_id");
    let friendly_id = boss_protocol::short_id_label(Some(short_id)).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator_inner = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner);
    let provider = Arc::new(RecordingHostAdapterProvider {
        inner: coordinator_inner.host_adapter(),
        requested: Mutex::new(Vec::new()),
    });
    coordinator_inner.set_host_adapter_provider(provider.clone());
    let coordinator = Arc::new(coordinator_inner);

    // The short id resolves and the execution is created and routed to
    // the requested host, exactly like the canonical-id form above.
    let execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(friendly_id.clone())
                .requested_host_id("zakalwe")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap();
    assert_eq!(
        execution.work_item_id, chore.id,
        "short id must resolve to the canonical task id"
    );
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;
    assert!(provider.requested.lock().await.iter().any(|host| host == "zakalwe"));

    // With that execution now live, a second `--host` request against the
    // same short id must hit the live-execution pre-check rather than
    // silently no-op past it.
    let live_states = Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new());
    live_states.register_spawn(1, &execution.id, "test", 1, None);
    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(friendly_id)
                .requested_host_id("zakalwe")
                .build(),
            live_states,
        )
        .unwrap_err();
    assert!(err.to_string().contains("already has a live execution"), "got: {err}");
}

/// `list_executions` unions in review-guide executions owned by a task via
/// the comparison -> series -> root-task join, but those rows keep their
/// own comparison `work_item_id`, not the task's. The `--host` live-execution
/// pre-check must not treat a live, unrelated review-guide run as a conflict
/// for the task itself: a `--host` launch for the task must still proceed
/// while only a comparison-owned guide run is live and no task-owned
/// execution is.
#[tokio::test]
async fn requested_host_ignores_live_review_guide_run_owned_by_a_different_comparison() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 1, &[]).unwrap();
    boss_engine_test_support::insert_host_capability(&db, "zakalwe", "driver=claude", "auto");
    let product = create_test_product(&db);
    let root = create_active_chore(&db, &product.id, "Task under review");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = ?1 WHERE id = ?2",
            rusqlite::params!["https://github.com/acme/widget.git", root],
        )
        .unwrap();
    let (_series_id, comparison_id) = seed_review_guide_series(&db, &root);
    let guide_execution = db
        .create_pr_review_guide_execution(&comparison_id, "acme/widget")
        .unwrap();

    // The guide run is live, but it is keyed by the comparison id, not the
    // task's id.
    let live_states = Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new());
    live_states.register_spawn(1, &guide_execution.id, "test", 1, None);

    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
    ));

    let execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(root.clone())
                .requested_host_id("zakalwe")
                .build(),
            live_states,
        )
        .unwrap();
    assert_eq!(execution.work_item_id, root);
}

/// Host-adapter provider that fails the first `adapter_for` call for a
/// chosen host id, then behaves like [`RecordingHostAdapterProvider`] for
/// every call after — including the very next retry for the *same* host,
/// so the test can tell "cancelled, never retried" apart from "retried and
/// happened to succeed the second time."
struct FlakyHostAdapterProvider {
    inner: Arc<dyn HostAdapter>,
    fail_host: String,
    requested: Mutex<Vec<String>>,
    failed_once: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl HostAdapterProvider for FlakyHostAdapterProvider {
    async fn adapter_for(&self, host: &Host) -> Result<Arc<dyn HostAdapter>> {
        self.requested.lock().await.push(host.id.clone());
        if host.id == self.fail_host && !self.failed_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err(anyhow::anyhow!("simulated SSH-unreachable failure for {}", host.id));
        }
        Ok(Arc::clone(&self.inner))
    }
}

/// The central invariant the `--host` rework is built on: a recoverable
/// pre-start failure (here, `host_adapter_provider.adapter_for` failing —
/// the SSH-unreachable case) on an execution with a request-scoped `--host`
/// constraint must cancel the execution rather than fall through to the
/// ordinary unpinned retry. Two enabled hosts are registered with free
/// slots so an unpinned retry has somewhere else to go; if the rework
/// regressed to falling through to `record_start_failure`, this test would
/// see the execution land on `spare` instead of ending up `Cancelled`.
#[tokio::test]
async fn requested_host_pre_start_failure_cancels_instead_of_retrying_elsewhere() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 1, &[]).unwrap();
    db.add_host("spare", "user@spare", 1, &[]).unwrap();
    boss_engine_test_support::insert_host_capability(&db, "zakalwe", "driver=claude", "auto");
    boss_engine_test_support::insert_host_capability(&db, "spare", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Flaky remote cleanup");

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator_inner =
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner).with_pre_start_retry_delays(Vec::new());
    let provider = Arc::new(FlakyHostAdapterProvider {
        inner: coordinator_inner.host_adapter(),
        fail_host: "zakalwe".to_string(),
        requested: Mutex::new(Vec::new()),
        failed_once: std::sync::atomic::AtomicBool::new(false),
    });
    coordinator_inner.set_host_adapter_provider(provider.clone());
    let coordinator = Arc::new(coordinator_inner);

    let execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .requested_host_id("zakalwe")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap();

    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Cancelled).await;

    let requested = provider.requested.lock().await.clone();
    assert!(
        requested.iter().any(|h| h == "zakalwe"),
        "expected the provider to be asked for the requested host, got {requested:?}",
    );
    assert!(
        !requested.iter().any(|h| h == "spare"),
        "a --host pre-start failure must not fall through to an unpinned retry \
         onto another eligible host, got {requested:?}",
    );
    assert!(
        db.execution_pinned_host(&execution.id).unwrap().is_none(),
        "cancel must not leave a durable pin behind",
    );
    let cancelled = db.get_execution(&execution.id).unwrap();
    assert!(
        cancelled.last_error.as_deref().is_some_and(|err| {
            err.contains("requested host dispatch failed during host adapter build")
                && err.contains("simulated SSH-unreachable failure")
        }),
        "requested-host pre-start cancel must persist the full cause chain on last_error; got {:?}",
        cancelled.last_error,
    );
}

/// Sibling of `requested_host_pre_start_failure_cancels_instead_of_retrying_elsewhere`
/// for the host-selection arm: the requested host is eligible at
/// `request_execution` time, then becomes ineligible before drain. The
/// cancel must persist `{err:#}` (the ineligibility summary, not just the
/// outer "became ineligible" label) onto `last_error`.
#[tokio::test]
async fn requested_host_became_ineligible_cancels_with_cause_chain() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 1, &[]).unwrap();
    boss_engine_test_support::insert_host_capability(&db, "zakalwe", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Host became ineligible");

    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            Arc::new(FakeExecutionRunner {
                pending: true,
                ..FakeExecutionRunner::default()
            }),
        )
        .with_pre_start_retry_delays(Vec::new()),
    );

    let execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .requested_host_id("zakalwe")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap();

    db.set_host_enabled("zakalwe", false).unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Cancelled).await;

    let cancelled = db.get_execution(&execution.id).unwrap();
    assert!(
        cancelled
            .last_error
            .as_deref()
            .is_some_and(|err| { err.contains("requested host became ineligible") && err.contains("disabled") }),
        "host-ineligible cancel must persist the inner ineligibility cause on last_error; got {:?}",
        cancelled.last_error,
    );
}

/// The interactive-pool concurrency cap
/// ([`MAX_CONCURRENT_INTERACTIVE_WORKERS`]): when the interactive pool
/// already carries the capped number of live workers, a drain pass holds
/// every main-pool `ready` row — no run starts, no cube work happens, the
/// row stays `ready`, and an operator-facing wait reason is recorded —
/// even though idle slots exist beyond the cap.
#[tokio::test]
async fn interactive_concurrency_cap_holds_ready_rows() {
    use boss_engine_runtime::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS;
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Held by cap");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);

    let cube = Arc::new(FakeCubeClient::default());
    // `pending: true` holds the run OPEN (a `work_runs` row with no
    // `finished_at`) so the post-cap-release assertion below has a stable
    // state to wait for — the default fake runner closes its run
    // instantly, which would race straight past the window under test.
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    // Pool has idle slots beyond the cap — the cap, not slot
    // availability, must be what holds the row.
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(MAX_CONCURRENT_INTERACTIVE_WORKERS + 4),
            cube.clone(),
            runner.clone(),
        )
        .with_pre_start_retry_delays(Vec::new())
        .with_dispatch_events(recording.clone()),
    );
    for i in 0..MAX_CONCURRENT_INTERACTIVE_WORKERS {
        coordinator
            .worker_pool()
            .claim_working(&format!("exec-busy-{i}"), None)
            .await
            .expect("idle slot below the cap");
    }

    coordinator.drain_ready_queue_for_test().await;

    // Never dispatched: no run, no cube activity, still `ready`.
    assert!(db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
    assert_eq!(cube.ensure_calls.lock().await.len(), 0);
    let held = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(held.status, ExecutionStatus::Ready);
    let reason = held.dispatch_wait_reason.unwrap_or_default();
    assert!(
        reason.contains("Waiting for an available worker"),
        "wait reason should say it is waiting for a worker, got: {reason}",
    );

    // `bossctl dispatch stats` derives the held-row view entirely from
    // this event — assert it, not just the DB-level wait reason above,
    // so a future refactor that drops the emit fails a test instead of
    // silently going unobserved.
    let events = recording.events_for(&execution.id).await;
    let cap_event = events
        .iter()
        .find(|e| {
            e.stage == boss_engine_runtime::dispatch_events::Stage::WorkerClaimed.as_str()
                && e.outcome == boss_engine_runtime::dispatch_events::Outcome::Skipped.as_str()
        })
        .expect("a WorkerClaimed/Skipped event must be emitted for the cap-held execution");
    assert_eq!(
        cap_event.details.get("reason").and_then(|v| v.as_str()),
        Some("interactive_concurrency_cap"),
        "details.reason must name the cap as the hold reason, got: {:?}",
        cap_event.details,
    );
    assert_eq!(
        cap_event.details.get("live_workers").and_then(|v| v.as_u64()),
        Some(MAX_CONCURRENT_INTERACTIVE_WORKERS as u64),
        "details.live_workers must record the live count at the cap check, got: {:?}",
        cap_event.details,
    );
    assert_eq!(
        cap_event.details.get("cap").and_then(|v| v.as_u64()),
        Some(MAX_CONCURRENT_INTERACTIVE_WORKERS as u64),
        "details.cap must record the active cap, got: {:?}",
        cap_event.details,
    );

    // One worker frees → the next drain dispatches the held row.
    coordinator.worker_pool().release_worker("worker-1", None).await;
    coordinator.drain_ready_queue_for_test().await;
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;
    assert!(
        !db.active_run_ids_for_execution(&execution.id).unwrap().is_empty(),
        "row must dispatch once the pool drops below the cap",
    );
}

/// [`ExecutionCoordinator::set_max_concurrent_interactive_workers`]
/// rejects `0` and anything above [`MAX_WORKER_POOL_SIZE`] with a message
/// naming the bounds, leaving the live value alone. Uses a full-size pool so the ceiling
/// under test is the compile-time [`MAX_WORKER_POOL_SIZE`], not the
/// live pool capacity (see
/// `set_max_concurrent_interactive_workers_clamps_to_live_pool_capacity`
/// for the shrunk-pool case).
#[tokio::test]
async fn set_max_concurrent_interactive_workers_rejects_zero_and_above_the_ceiling() {
    use boss_engine_runtime::coordinator::{MAX_CONCURRENT_INTERACTIVE_WORKERS, MAX_WORKER_POOL_SIZE};
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner::default());
    let coordinator = ExecutionCoordinator::new(db, WorkerPool::new(MAX_WORKER_POOL_SIZE), cube, runner);

    let err = coordinator
        .set_max_concurrent_interactive_workers(0)
        .expect_err("0 must be rejected, not silently clamped to 1");
    assert!(err.contains("at least 1"), "error should explain the floor, got: {err}");
    assert_eq!(
        coordinator.max_concurrent_interactive_workers(),
        MAX_CONCURRENT_INTERACTIVE_WORKERS,
        "a rejected set must not change the live value",
    );

    let outcome = coordinator
        .set_max_concurrent_interactive_workers(100)
        .expect("the ceiling itself applies verbatim");
    assert_eq!(outcome.applied, MAX_WORKER_POOL_SIZE);
    assert_eq!(outcome.clamped_from, None);

    let err = coordinator
        .set_max_concurrent_interactive_workers(101)
        .expect_err("above-ceiling values are refused, not clamped");
    assert!(
        err.contains("between 1 and 100"),
        "error should name the bounds, got: {err}"
    );
    assert_eq!(coordinator.max_concurrent_interactive_workers(), MAX_WORKER_POOL_SIZE);

    let outcome = coordinator
        .set_max_concurrent_interactive_workers(12)
        .expect("an in-range value applies verbatim");
    assert_eq!(outcome.applied, 12);
    assert_eq!(outcome.clamped_from, None);
    assert_eq!(coordinator.max_concurrent_interactive_workers(), 12);
}

/// On a `BOSS_WORKER_POOL_SIZE`-shrunk instance (a test instance, e.g.
/// pool size 2), the clamp ceiling must be the live pool capacity, not
/// the compile-time [`MAX_WORKER_POOL_SIZE`] — otherwise `--set 16` is
/// accepted unclamped and `bossctl agents pools` prints a cap the pool
/// can never fill, reproducing the exact capacity-vs-cap contradiction
/// this clamp exists to prevent.
#[tokio::test]
async fn set_max_concurrent_interactive_workers_clamps_to_live_pool_capacity() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner::default());
    let coordinator = ExecutionCoordinator::new(db, WorkerPool::new(2), cube, runner);

    let outcome = coordinator
        .set_max_concurrent_interactive_workers(16)
        .expect("above-capacity values clamp rather than error");
    assert_eq!(
        outcome.applied, 2,
        "clamp must use the live 2-slot pool capacity, not MAX_WORKER_POOL_SIZE"
    );
    assert_eq!(outcome.clamped_from, Some(16));
    assert_eq!(coordinator.max_concurrent_interactive_workers(), 2);
}

/// Raising the interactive-pool concurrency cap live — without
/// recreating the coordinator, mirroring what `bossctl dispatch
/// concurrency --set N` does against a running engine — lets a row
/// already held at the old cap dispatch on the very next drain pass.
/// This is the behavior the `SetDispatchConcurrency` RPC handler's
/// `kick()` call exists for: a bare atomic store is not itself
/// observed until something re-runs `drain_ready_queue`.
#[tokio::test]
async fn raising_interactive_concurrency_cap_live_unblocks_held_rows() {
    use boss_engine_runtime::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS;
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Held then unblocked");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(MAX_CONCURRENT_INTERACTIVE_WORKERS + 4),
            cube,
            runner,
        )
        .with_pre_start_retry_delays(Vec::new()),
    );
    for i in 0..MAX_CONCURRENT_INTERACTIVE_WORKERS {
        coordinator
            .worker_pool()
            .claim_working(&format!("exec-busy-{i}"), None)
            .await
            .expect("idle slot below the cap");
    }

    coordinator.drain_ready_queue_for_test().await;
    assert!(
        db.active_run_ids_for_execution(&execution.id).unwrap().is_empty(),
        "row must be held at the cap before it is raised",
    );

    // Raise the cap live (no new coordinator, no released worker) —
    // exactly what the RPC handler does — then re-drain without
    // freeing any of the already-claimed slots.
    let outcome = coordinator
        .set_max_concurrent_interactive_workers(MAX_CONCURRENT_INTERACTIVE_WORKERS + 1)
        .expect("in-range raise applies verbatim");
    assert_eq!(outcome.applied, MAX_CONCURRENT_INTERACTIVE_WORKERS + 1);
    coordinator.drain_ready_queue_for_test().await;

    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;
    assert!(
        !db.active_run_ids_for_execution(&execution.id).unwrap().is_empty(),
        "row must dispatch once the live cap is raised, with no slot ever released",
    );
}

/// PR3 routing: an execution pinned to a host that is registered but
/// disabled finds no eligible host. The dispatch records a
/// `no_eligible_host` pre-start failure (leaving the row recoverable)
/// and never starts a run.
#[tokio::test]
async fn pin_to_disabled_host_yields_no_eligible_host() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 2, &[]).unwrap();
    db.set_host_enabled("zakalwe", false).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Pinned to disabled");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    db.set_execution_pinned_host(&execution.id, Some("zakalwe")).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    // No retry delays → a single pre-start failure is terminal, so the
    // assertion doesn't race a backoff timer.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_pre_start_retry_delays(Vec::new()),
    );

    let worker_id = coordinator
        .worker_pool()
        .claim_worker(&execution.id, None)
        .await
        .expect("worker available");
    let result = coordinator
        .schedule_execution_for_test(&execution, &worker_id, DispatchAdmission::Queued)
        .await;
    assert!(result.is_err(), "no eligible host must fail the dispatch");

    // No worker run was ever started, and no cube work happened.
    assert!(db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
    assert_eq!(cube.ensure_calls.lock().await.len(), 0);
    // The failure surfaced as a `no_eligible_host` attention item.
    let items = db.list_attention_items(&execution.id).unwrap();
    assert!(
        items.iter().any(|i| i.kind == "no_eligible_host"),
        "expected a no_eligible_host attention item, got {:?}",
        items.iter().map(|i| &i.kind).collect::<Vec<_>>(),
    );
}

#[tokio::test]
async fn host_selection_fails_closed_when_enabled_local_has_no_driver_capability() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    // `drivers-probed=true` says discovery completed: with no `driver=` row,
    // the enabled local host must fail closed instead of getting test-only
    // capability fabrication from the scheduling path.
    boss_engine_test_support::insert_host_capability(&db, "local", "drivers-probed=true", "auto");

    let product = create_test_product(&db);
    db.set_product_default_driver(&product.id, Some("claude")).unwrap();
    let chore = create_test_chore(&db, product.id.clone(), "Requires Claude");
    db.replace_auto_host_capabilities("local", &["drivers-probed=true".to_owned()])
        .unwrap();
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();

    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
    ));
    let worker_id = coordinator
        .worker_pool()
        .claim_worker(&execution.id, None)
        .await
        .expect("worker available");
    let err = coordinator
        .schedule_execution_for_test(&execution, &worker_id, DispatchAdmission::Queued)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("no enabled host has driver claude"),
        "got: {err:#}"
    );
    assert!(err.to_string().contains("local: missing driver claude"), "got: {err:#}");
}

#[tokio::test]
async fn pinned_unhosted_bedrock_fails_host_selection_without_reroute() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.replace_auto_host_capabilities("local", &["drivers-probed=true".to_owned(), "driver=claude".to_owned()])
        .unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Pinned unhosted bedrock");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some("bedrock".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(execution.driver.as_deref(), Some("bedrock"));

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner)
            .with_pre_start_retry_delays(Vec::new()),
    );
    let worker_id = coordinator
        .worker_pool()
        .claim_worker(&execution.id, None)
        .await
        .expect("worker available");
    let err = coordinator
        .schedule_execution_for_test(&execution, &worker_id, DispatchAdmission::Queued)
        .await
        .unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("no enabled host has driver bedrock") || message.contains("missing driver bedrock"),
        "got: {message}"
    );
    assert!(db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
    assert_eq!(cube.ensure_calls.lock().await.len(), 0);
    let refreshed = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(
        refreshed.driver.as_deref(),
        Some("bedrock"),
        "the pin must not be rerouted onto another driver"
    );
}

/// The `no_eligible_host` pre-start failure used to emit NO dispatch
/// event, so the per-execution timeline went silent after
/// `worker_claimed` and the stall watchdog mislabelled it a
/// `worker_claimed` stall ~30s later (the exact shape that hid the
/// automation-pool stall). It must now emit a terminal
/// `host_selected:error` carrying the reason, so the blocker is named
/// in dispatch.jsonl and — because the watchdog treats any `error`
/// outcome as terminal — it is never re-flagged as a stall.
#[tokio::test]
async fn no_eligible_host_emits_terminal_host_selected_error_event() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 2, &[]).unwrap();
    db.set_host_enabled("zakalwe", false).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Pinned to disabled");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    db.set_execution_pinned_host(&execution.id, Some("zakalwe")).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone())
            .with_pre_start_retry_delays(Vec::new()),
    );

    let worker_id = coordinator
        .worker_pool()
        .claim_worker(&execution.id, None)
        .await
        .expect("worker available");
    let result = coordinator
        .schedule_execution_for_test(&execution, &worker_id, DispatchAdmission::Queued)
        .await;
    assert!(result.is_err(), "no eligible host must fail the dispatch");

    let events = recording.events_for(&execution.id).await;
    let host_selected = events
        .iter()
        .find(|e| e.stage == "host_selected")
        .unwrap_or_else(|| panic!("expected a host_selected event; got {events:#?}"));
    assert_eq!(
        host_selected.outcome, "error",
        "no_eligible_host must surface as host_selected:error",
    );
    assert_eq!(
        host_selected.details.get("reason").and_then(|v| v.as_str()),
        Some("no_eligible_host"),
        "host_selected:error must name the blocker reason",
    );
    assert!(
        host_selected.error_message.is_some(),
        "host_selected:error must carry the ineligibility detail",
    );
    // Terminal for the stall watchdog (any error outcome is terminal),
    // so the silent `worker_claimed` stall can never re-present.
    assert!(
        boss_engine_runtime::dispatch_reader::is_terminal_event(host_selected),
        "host_selected:error must be a terminal dispatch event",
    );
    // The failure short-circuited before any cube repo work.
    assert_eq!(cube.ensure_calls.lock().await.len(), 0);
}

/// `cube_default_workspace_root_for_test` mirrors the production
/// helper so tests can construct a `workspace_root` value that
/// `workspace_root_is_cube_default` would accept, without
/// mutating process-wide env vars (which would race other tests
/// in the same crate).
fn cube_default_workspace_root_for_test() -> PathBuf {
    if let Some(d) = std::env::var_os("CUBE_DATA_DIR") {
        return PathBuf::from(d).join("workspaces");
    }
    if let Some(d) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(d).join("cube/workspaces");
    }
    let home = std::env::var_os("HOME").expect(
        "test requires HOME, CUBE_DATA_DIR, or XDG_DATA_HOME to be set so we can \
             construct a cube-default workspace_root that the helper recognises",
    );
    PathBuf::from(home).join(".local/share/cube/workspaces")
}

/// Q6 / Follow-up chore #8: the cold-repo probe raises an
/// advisory `repo_cold_pool` attention item on the first dispatch
/// against a previously-unseen URL whose cube pool config matches
/// auto-provision defaults. Across two dispatches against the
/// same URL only one item is written, and `cube repo list` is
/// only called once — both dispatches still drive the execution
/// to `running`.
#[tokio::test]
async fn cold_repo_probe_raises_advisory_once_across_repeated_dispatches() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let origin = "git@github.com:spinyfin/mono.git";
    let product = create_test_product_with_repo(&db, "Boss", Some(origin));
    // Two chores → two executions against the same product/URL.
    let chore_a = create_test_chore(&db, product.id.clone(), "Cleanup A");
    let chore_b = create_test_chore(&db, product.id.clone(), "Cleanup B");
    db.reconcile_product_executions(&product.id).unwrap();

    // Cube reports a single repo whose pool config exactly
    // matches the auto-provisioned defaults — `cube repo add`
    // / `cube repo configure` were never run.
    let default_repo = CubeRepoSummary {
        repo_id: "mono".to_owned(),
        origin: origin.to_owned(),
        main_branch: "main".to_owned(),
        workspace_root: cube_default_workspace_root_for_test(),
        workspace_prefix: "mono-agent-".to_owned(),
        source: None,
    };
    let cube = Arc::new(FakeCubeClient::default().with_repos(vec![default_repo]));
    // Pool size 2 so both executions can dispatch concurrently.
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        cube.clone(),
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..FakeExecutionRunner::default()
        }),
    ));
    coordinator.kick();

    let exec_a = db.list_executions(Some(&chore_a.id)).unwrap().pop().unwrap();
    let exec_b = db.list_executions(Some(&chore_b.id)).unwrap().pop().unwrap();
    wait_for_execution_status(db.as_ref(), &exec_a.id, ExecutionStatus::Running).await;
    wait_for_execution_status(db.as_ref(), &exec_b.id, ExecutionStatus::Running).await;

    // Two ensure_repo calls (one per execution), but list_repos
    // was deduplicated to exactly one round-trip.
    assert_eq!(cube.ensure_calls.lock().await.len(), 2);
    assert_eq!(*cube.list_repos_calls.lock().await, 1);

    // Exactly one advisory item across both executions. It
    // attaches to the execution that hit the probe first.
    let attn_a = db.list_attention_items(&exec_a.id).unwrap();
    let attn_b = db.list_attention_items(&exec_b.id).unwrap();
    let cold_items: Vec<_> = attn_a
        .iter()
        .chain(attn_b.iter())
        .filter(|item| item.kind == "repo_cold_pool")
        .collect();
    assert_eq!(
        cold_items.len(),
        1,
        "expected exactly one repo_cold_pool item across both executions, \
             got {} (exec_a: {} items, exec_b: {} items)",
        cold_items.len(),
        attn_a.len(),
        attn_b.len(),
    );
    let item = cold_items[0];
    assert_eq!(item.status, "open");
    assert!(
        item.body_markdown
            .contains("cube repo ensure --origin git@github.com:spinyfin/mono.git"),
        "body should name the override command verbatim; got: {}",
        item.body_markdown,
    );
    assert!(
        item.body_markdown.contains(origin),
        "body should echo the repo origin; got: {}",
        item.body_markdown,
    );
}

/// A repo whose cube pool config has been customised (custom
/// `workspace_root` or `workspace_prefix`) is the steady-state we
/// don't want to nag about. Even though it's the first dispatch
/// in this engine's lifetime, no `repo_cold_pool` item should
/// land.
#[tokio::test]
async fn cold_repo_probe_stays_silent_when_pool_is_customised() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let origin = "git@github.com:spinyfin/mono.git";
    let product = create_test_product_with_repo(&db, "Boss", Some(origin));
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let custom_repo = CubeRepoSummary {
        repo_id: "mono".to_owned(),
        origin: origin.to_owned(),
        main_branch: "main".to_owned(),
        workspace_root: PathBuf::from("/Users/operator/Documents/dev/workspaces"),
        workspace_prefix: "mono-agent-".to_owned(),
        source: None,
    };
    let cube = Arc::new(FakeCubeClient::default().with_repos(vec![custom_repo]));
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..FakeExecutionRunner::default()
        }),
    ));
    coordinator.kick();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    assert_eq!(*cube.list_repos_calls.lock().await, 1);
    let items = db.list_attention_items(&execution.id).unwrap();
    assert!(
        items.iter().all(|i| i.kind != "repo_cold_pool"),
        "no repo_cold_pool item should be raised for a customised pool; got: {:?}",
        items.iter().map(|i| &i.kind).collect::<Vec<_>>(),
    );
}

#[test]
fn repo_has_default_pool_config_recognises_defaults_only() {
    use super::helpers::{CubeRepoSummary, repo_has_default_pool_config};
    // A repo whose every field matches the auto-provisioned
    // defaults — the case the probe should flag.
    let default_root = cube_default_workspace_root_for_test();
    let base = CubeRepoSummary {
        repo_id: "nimbus".to_owned(),
        origin: "git@github.com:myorg/nimbus.git".to_owned(),
        main_branch: "main".to_owned(),
        workspace_root: default_root.clone(),
        workspace_prefix: "nimbus-agent-".to_owned(),
        source: None,
    };
    assert!(repo_has_default_pool_config(&base));

    // A custom main_branch means the operator has touched the
    // config — stay silent.
    let mut customised = base.clone();
    customised.main_branch = "trunk".to_owned();
    assert!(!repo_has_default_pool_config(&customised));

    // `source` overlay means the user is sharing a local clone;
    // pool is explicitly configured.
    let mut with_source = base.clone();
    with_source.source = Some(PathBuf::from("/Users/dev/Documents/dev/nimbus"));
    assert!(!repo_has_default_pool_config(&with_source));

    // Custom workspace_prefix that doesn't match the auto-derived
    // `{repo_id}-agent-` shape.
    let mut custom_prefix = base.clone();
    custom_prefix.workspace_prefix = "nimbus-pool-".to_owned();
    assert!(!repo_has_default_pool_config(&custom_prefix));

    // Custom workspace_root anywhere outside cube's data dir.
    let mut custom_root = base;
    custom_root.workspace_root = PathBuf::from("/Users/dev/Documents/dev/workspaces");
    assert!(!repo_has_default_pool_config(&custom_root));
}

#[tokio::test]
async fn slot_id_from_outcome_is_stamped_onto_run_agent_id() {
    // When the runner reports a real pane slot back via
    // RunOutcome.slot_id, the coordinator must overwrite the run
    // record's `agent_id` with `worker-{slot}` before recording
    // completion. This is what makes `bossctl agents list` show
    // one entry per active pane instead of collapsing every
    // dispatched run into the worker-pool placeholder.
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    // Pool has only one slot, so the worker-pool placeholder
    // would otherwise be `worker-1`. The runner reports slot 5
    // — the assertion below proves the slot value won, not the
    // pool placeholder.
    let runner = Arc::new(FakeExecutionRunner {
        slot_id: Some(5),
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner));
    coordinator.kick();

    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(run.status, "active");
    assert!(run.finished_at.is_none());
    assert_eq!(run.agent_id, "worker-5");
}

#[tokio::test]
async fn pane_spawn_run_does_not_release_worker_pool_slot() {
    // The tmux-hosted pane outlives the `run_execution` call —
    // PaneSpawnRunner returns Ok(WorkerPaneAlive) the instant the
    // tmux worker spawn completes, but the user-visible worker
    // is just getting started. If the coordinator freed the
    // WorkerPool slot at that moment, the next dispatch could
    // re-claim a slot that still belongs to a live worker.
    // Outcomes that carry slot_id = Some(N) must keep
    // the slot claimed until `release_worker_pane` fires.
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        slot_id: Some(1),
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner));
    coordinator.kick();

    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    // Slot 1 still belongs to the (notionally) live pane. Only
    // `release_worker_pane` (driven by completion / force release
    // / shutdown) is allowed to free it.
    assert_eq!(
        coordinator.worker_pool().idle_count().await,
        0,
        "WorkerPool slot must stay claimed while the tmux worker is alive"
    );
}

#[tokio::test]
async fn release_worker_and_kick_frees_pool_slot() {
    // The deferred-release helper called from
    // `ServerState::release_worker_pane` after the pane RPC
    // returns. After it runs, the matching pool slot is idle
    // again and the next claim succeeds.
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let cube = Arc::new(FakeCubeClient::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db,
        WorkerPool::new(2),
        cube,
        Arc::new(FakeExecutionRunner::default()),
    ));

    let claimed = coordinator
        .worker_pool()
        .claim_worker("exec-pre", None)
        .await
        .expect("pool has free slots");
    assert_eq!(coordinator.worker_pool().idle_count().await, 1);

    coordinator
        .release_worker_and_kick(&claimed, "exec-pre", Some("ws-1"))
        .await;

    assert_eq!(
        coordinator.worker_pool().idle_count().await,
        2,
        "release_worker_and_kick must return the slot to the idle pool",
    );
    // Idempotent: a second release on the same already-idle slot
    // is a no-op (the pane-spawn lifecycle can racily re-enter
    // this path from completion + chore-done).
    coordinator
        .release_worker_and_kick(&claimed, "exec-pre", Some("ws-1"))
        .await;
    assert_eq!(coordinator.worker_pool().idle_count().await, 2);
}

#[tokio::test]
async fn missing_slot_id_leaves_worker_pool_placeholder_in_agent_id() {
    // Runners without a pane leave slot_id = None. The coordinator
    // must not touch agent_id in that case — the worker-pool
    // placeholder set at run-create time stays.
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner));
    coordinator.kick();

    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(run.agent_id, "worker-1");
}

#[tokio::test]
async fn successful_run_leaves_execution_running_and_releases_worker() {
    for enabled in [true, false] {
        let dir = tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
        db.reconcile_product_executions(&product.id).unwrap();

        let cube = Arc::new(FakeCubeClient::default());
        let runner = Arc::new(FakeExecutionRunner::default());
        let mut coordinator = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner);
        coordinator.set_worker_run_lifetime(Arc::new(move || enabled));
        let coordinator = Arc::new(coordinator);
        coordinator.kick();

        let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
        wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

        for _ in 0..3000 {
            if !db.list_attention_items(&execution.id).unwrap().is_empty() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let execution = db.get_execution(&execution.id).unwrap();
        assert_eq!(execution.status, ExecutionStatus::Running);
        assert_eq!(execution.cube_lease_id.as_deref(), Some("lease-1"));
        let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
        assert_eq!(run.status, if enabled { "active" } else { "completed" });
        assert_eq!(run.finished_at.is_none(), enabled);
        assert_eq!(coordinator.worker_pool().idle_count().await, 1);
        assert_eq!(db.list_attention_items(&execution.id).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn start_failure_marks_execution_failed_and_releases_worker() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        ..FakeCubeClient::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    coordinator.kick();
    wait_for_execution_status(
        db.as_ref(),
        &db.list_executions(Some(&chore.id)).unwrap()[0].id,
        ExecutionStatus::Failed,
    )
    .await;

    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    assert_eq!(execution.status, ExecutionStatus::Failed);
    let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_text.as_deref(), Some("cube workspace lease failed"));
    assert_eq!(coordinator.worker_pool().idle_count().await, 1);
}

/// Runner double for a successful remote launch: the worker registers its
/// live state (as remote hooks do) and the outcome is `WorkerPaneAlive` with
/// no local slot.
struct RemoteStyleRunner {
    live_states: Arc<boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry>,
}

#[async_trait]
impl ExecutionRunner for RemoteStyleRunner {
    async fn run_execution(
        &self,
        _worker_id: &str,
        execution: &WorkExecution,
        _work_item: &WorkItem,
        _workspace_path: &std::path::Path,
        _cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        self.live_states.register_spawn(40, &execution.id, "model", 0, None);
        Ok(RunOutcome {
            wait_state: RunWaitState::WorkerPaneAlive,
            result_summary: Some("remote launched".to_owned()),
            attention: None,
            slot_id: None,
            spawn_config: None,
        })
    }
}

#[tokio::test]
async fn successful_remote_launch_keeps_persona_lease_and_live_state() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Remote work");
    db.reconcile_product_executions(&product.id).unwrap();

    let live_states =
        Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::with_work_db(db.clone()));
    let runner = Arc::new(RemoteStyleRunner {
        live_states: live_states.clone(),
    });
    let mut inner = ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        runner,
    );
    inner.set_live_worker_states(live_states.clone());
    let coordinator = Arc::new(inner);
    coordinator.kick();

    let execution_id = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap().id;
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Running).await;
    // The local dispatch-pool claim is returned by the cleanup tail; wait for it.
    for _ in 0..100 {
        if coordinator.worker_pool().idle_count().await == 1 {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(coordinator.worker_pool().idle_count().await, 1, "pool claim returned");

    // The remote process is still alive: its persona stays reserved and its
    // live-state entry survives, so another worker cannot be given its name.
    let persona = db.persona_display_name(&execution_id).unwrap().expect("persona");
    assert!(live_states.is_run_live(&execution_id), "live state survives");
    assert_eq!(live_states.get(40).unwrap().name, persona);
    let second_chore = create_test_chore(&db, product.id.clone(), "Second");
    db.reconcile_product_executions(&product.id).unwrap();
    let second = db.list_executions(Some(&second_chore.id)).unwrap().pop().unwrap();
    db.start_execution_run(&second.id, "worker-9", "mono", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    let second_persona = db.persona_display_name(&second.id).unwrap().expect("second persona");
    assert_ne!(second_persona, persona, "reserved persona must not be reallocated");
}

// ── `critical` priority: the human-only escape hatch ─────────────────────
//
// See `work/critical_priority.rs`. A critical row is sorted ahead of every
// non-critical row, is not held by the interactive concurrency cap, and
// still dispatches under an operator pause. These tests pin each of those
// three properties against the gates in `drain_ready_queue`.

fn raise_to_critical(db: &WorkDb, task_id: &str) {
    db.update_work_item_as_actor(
        task_id,
        WorkItemPatch {
            priority: Some("critical".to_owned()),
            ..WorkItemPatch::default()
        },
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
    )
    .expect("a human may raise to critical");
}

/// With the interactive pool at its concurrency cap, a drain pass still
/// dispatches a `critical` row into one of the idle slots beyond the cap,
/// while a sibling `high` row is held by the cap exactly as before.
#[tokio::test]
async fn critical_item_dispatches_past_a_full_interactive_cap() {
    use boss_engine_runtime::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS;
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let urgent = create_test_chore(&db, product.id.clone(), "Critical fix");
    let ordinary = create_test_chore(&db, product.id.clone(), "Held by cap");
    db.reconcile_product_executions(&product.id).unwrap();
    // Raised AFTER its execution was queued: the exemption keys on the
    // task's current level, not the level at enqueue time.
    raise_to_critical(&db, &urgent.id);
    let urgent_execution = db.list_executions(Some(&urgent.id)).unwrap().pop().unwrap();
    let ordinary_execution = db.list_executions(Some(&ordinary.id)).unwrap().pop().unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(MAX_CONCURRENT_INTERACTIVE_WORKERS + 4),
            cube.clone(),
            runner.clone(),
        )
        .with_pre_start_retry_delays(Vec::new())
        .with_dispatch_events(recording.clone()),
    );
    for i in 0..MAX_CONCURRENT_INTERACTIVE_WORKERS {
        coordinator
            .worker_pool()
            .claim_working(&format!("exec-busy-{i}"), None)
            .await
            .expect("idle slot below the cap");
    }

    coordinator.drain_ready_queue_for_test().await;

    wait_for_execution_status(db.as_ref(), &urgent_execution.id, ExecutionStatus::Running).await;
    assert!(
        !db.active_run_ids_for_execution(&urgent_execution.id)
            .unwrap()
            .is_empty(),
        "the critical row must take a slot beyond the cap",
    );
    let request_recorded = recording
        .events_for(&urgent_execution.id)
        .await
        .into_iter()
        .find(|e| e.stage == boss_engine_runtime::dispatch_events::Stage::RequestRecorded.as_str())
        .expect("the critical row must enter the dispatch pipeline");
    assert_eq!(
        request_recorded.details.get("critical").and_then(|v| v.as_bool()),
        Some(true),
        "dispatch events must flag the row as critical for `bossctl dispatch stats`: {:?}",
        request_recorded.details,
    );

    let held = db.get_execution(&ordinary_execution.id).unwrap();
    assert_eq!(
        held.status,
        ExecutionStatus::Ready,
        "the ordinary row stays held by the cap"
    );
    assert!(
        held.dispatch_wait_reason
            .unwrap_or_default()
            .contains("Waiting for an available worker"),
        "the ordinary row must still report the cap hold",
    );
    // No worker was preempted or killed to make room.
    assert_eq!(
        coordinator.worker_pool().busy_count().await,
        MAX_CONCURRENT_INTERACTIVE_WORKERS + 1,
        "the critical row must add a live worker, never replace one",
    );
}

/// A `critical` row beats an older `high` row that also carries a higher
/// execution-level priority for the single free slot: the critical key
/// sorts ahead of dispatch class, execution priority, and age alike.
#[tokio::test]
async fn critical_item_is_picked_before_older_high_priority_items() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let older = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Older high")
                .priority("high")
                .build(),
        )
        .unwrap();
    let newer = create_test_chore(&db, product.id.clone(), "Newer critical");
    db.reconcile_product_executions(&product.id).unwrap();
    // The older row also wins every pre-existing tiebreak: a bumped
    // execution-level priority on top of its earlier creation.
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(older.id.clone())
            .priority(10)
            .build(),
    )
    .unwrap();
    raise_to_critical(&db, &newer.id);

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_pre_start_retry_delays(Vec::new()),
    );
    coordinator.drain_ready_queue_for_test().await;

    let newer_execution = db.list_executions(Some(&newer.id)).unwrap().pop().unwrap();
    wait_for_execution_status(db.as_ref(), &newer_execution.id, ExecutionStatus::Running).await;
    let older_execution = db.list_executions(Some(&older.id)).unwrap().pop().unwrap();
    assert_eq!(
        older_execution.status,
        ExecutionStatus::Ready,
        "the older high-priority row must still be queued behind the critical one",
    );
}

/// Under an operator dispatch pause a `critical` row still dispatches,
/// while a non-critical row stays held with the ordinary pause reason —
/// and the pause itself is untouched.
#[tokio::test]
async fn critical_item_dispatches_while_dispatch_is_paused_and_non_critical_stays_held() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let urgent = create_test_chore(&db, product.id.clone(), "Critical fix");
    let ordinary = create_test_chore(&db, product.id.clone(), "Ordinary");
    db.reconcile_product_executions(&product.id).unwrap();
    raise_to_critical(&db, &urgent.id);
    let urgent_execution = db.list_executions(Some(&urgent.id)).unwrap().pop().unwrap();
    let ordinary_execution = db.list_executions(Some(&ordinary.id)).unwrap().pop().unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(2), cube.clone(), runner.clone())
            .with_pre_start_retry_delays(Vec::new())
            .with_dispatch_events(recording.clone()),
    );
    coordinator.pause_dispatch(
        0,
        DispatchPauseOrigin::Operator,
        PauseReason::new("test: operator pause").unwrap(),
    );

    coordinator.drain_ready_queue_for_test().await;

    wait_for_execution_status(db.as_ref(), &urgent_execution.id, ExecutionStatus::Running).await;
    let held = db.get_execution(&ordinary_execution.id).unwrap();
    assert_eq!(
        held.status,
        ExecutionStatus::Ready,
        "the non-critical row must stay held"
    );
    assert_eq!(
        held.dispatch_wait_reason.as_deref(),
        Some("dispatch_paused"),
        "the held row reports the ordinary pause reason",
    );
    assert!(
        coordinator.is_dispatch_paused(),
        "dispatching a critical row must not resume global dispatch",
    );
    assert_eq!(
        coordinator.dispatch_paused_reason().as_deref(),
        Some("test: operator pause"),
        "the pause reason is untouched",
    );
}

/// The one pause a `critical` row does NOT get past: a breaker-origin
/// pause means the spawn path itself is broken, so the row is held like
/// everything else rather than spent against a dead path.
#[tokio::test]
async fn critical_item_is_still_held_by_a_breaker_pause() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let urgent = create_test_chore(&db, product.id.clone(), "Critical fix");
    db.reconcile_product_executions(&product.id).unwrap();
    raise_to_critical(&db, &urgent.id);
    let urgent_execution = db.list_executions(Some(&urgent.id)).unwrap().pop().unwrap();

    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    ));
    coordinator.pause_dispatch(
        0,
        DispatchPauseOrigin::Breaker,
        PauseReason::new("test: breaker pause").unwrap(),
    );

    coordinator.drain_ready_queue_for_test().await;

    assert_eq!(
        runner.calls.lock().await.len(),
        0,
        "no run may start under a breaker pause"
    );
    let held = db.get_execution(&urgent_execution.id).unwrap();
    assert_eq!(held.status, ExecutionStatus::Ready);
    assert_eq!(held.dispatch_wait_reason.as_deref(), Some("dispatch_paused"));
}

#[test]
fn critical_rows_are_oldest_first_despite_execution_priority_and_class() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let product = create_test_product(&db);
    let older = create_test_chore(&db, product.id.clone(), "Older critical");
    let newer = create_test_chore(&db, product.id.clone(), "Newer critical");
    db.reconcile_product_executions(&product.id).unwrap();
    raise_to_critical(&db, &older.id);
    raise_to_critical(&db, &newer.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET created_at = '2026-01-01T00:00:00Z' WHERE work_item_id = ?1",
            rusqlite::params![older.id],
        )
        .unwrap();
    db.connect().unwrap().execute(
        "UPDATE work_executions SET created_at = '2026-01-02T00:00:00Z', priority = 10, kind = 'revision_implementation' WHERE work_item_id = ?1",
        rusqlite::params![newer.id],
    ).unwrap();
    let ready = db.list_ready_executions().unwrap();
    assert_eq!(ready[0].work_item_id, older.id);
    assert_eq!(ready[1].work_item_id, newer.id);
}

#[tokio::test]
async fn kiro_requested_host_rejects_remote_mac_even_with_advertised_driver_and_full_share() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    db.add_host("remote-mac", "user@remote-mac", 1, &[]).unwrap();
    for host in ["local", "remote-mac"] {
        for cap in ["driver=kiro", "drivers-probed=true", "os=macos"] {
            boss_engine_test_support::insert_host_capability(&db, host, cap, "auto");
        }
    }
    db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit {
        kiro: 100,
        ..boss_protocol::DriverTrafficSplit::new(0, 0, 0, 0)
    })
    .unwrap();
    let product = create_test_product(&db);
    db.set_product_default_driver(&product.id, Some("kiro")).unwrap();
    let chore = create_test_chore(&db, product.id, "Kiro local admission");
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
    ));
    let err = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .requested_host_id("remote-mac")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap_err();
    assert!(err.to_string().contains("kiro-qualified-host=local-macos"), "{err}");
    assert!(db.list_executions(Some(&chore.id)).unwrap().is_empty());
    let execution = coordinator
        .request_execution_via_db(
            RequestExecutionInput::builder()
                .work_item_id(chore.id)
                .requested_host_id("local")
                .build(),
            Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
        )
        .unwrap();
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert!(db.execution_pinned_host(&execution.id).unwrap().is_none());
    assert_eq!(db.list_executions(Some(&execution.work_item_id)).unwrap().len(), 1);
}
