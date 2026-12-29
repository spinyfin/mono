//! Verify `bossctl work project-plan` produces identical output with
//! `client_operator_api` on and off against one fixture, and never falls back
//! to `state.db` on `UNIMPLEMENTED` or a missing API socket.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    ClientServer, ClientServerStart, EngineHealth, EngineStatus, LocalOperationAdmission, RunningServer,
};
use boss_client_operator::{OperatorRuntime, OperatorServices};
use boss_engine::work::{
    CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, SubmitWorkerProposalInput, WorkDb,
};
use boss_feature_flags::{CLIENT_OPERATOR_API_FLAG, FeatureFlagsStore};
use boss_protocol::{
    AppUpdatePhase, AppUpdateResult, Confidence, CoordinatorAccess, CreateProjectInput, EffortLevel,
    EngineToAppRequest, EngineToAppResponse, FrontendRequest, ProjectPlan, ProjectPlanEntry,
    ProjectPlanProposalPayload, ProposalKind, ProposalState, TaskKind,
};
use boss_work_db_fixtures::WorkDbFixtures;
use tokio::sync::watch;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::Status;

mod hosts_switch_parity;

struct TestRuntime {
    flags: Arc<FeatureFlagsStore>,
    db: WorkDb,
    reads: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl OperatorRuntime for TestRuntime {
    fn host_db(&self) -> WorkDb {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.db.clone()
    }
    fn host_provisioning_enabled(&self) -> bool {
        self.flags
            .is_enabled(boss_feature_flags::OPERATOR_HOST_PROVISIONING_FLAG)
    }
    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        boss_protocol::WrapperPushOutcome::Skipped {
            reason: "HOME unset; cannot determine control-socket dir".into(),
        }
    }

    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, _request: &FrontendRequest) -> Result<(), Box<Status>> {
        Ok(())
    }

    async fn send_to_app(
        &self,
        _request: EngineToAppRequest,
        _wait: std::time::Duration,
    ) -> Result<EngineToAppResponse, Box<Status>> {
        Ok(EngineToAppResponse::AppUpdate {
            result: Ok(AppUpdateResult {
                status: AppUpdatePhase::UpToDate,
                from: Some("1.0.0".into()),
                to: None,
                attempt: None,
                reason: None,
                app_version: "1.0.0".into(),
            }),
        })
    }

    fn engine_version(&self) -> String {
        "1.0.0".into()
    }
}

struct AllowAll;

impl LocalOperationAdmission for AllowAll {
    fn admit(
        &self,
        _peer_pid: Option<i32>,
        _verb: &str,
        _access: CoordinatorAccess,
        _is_read: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// The real operator services and feature-flag store behind a real
/// `ClientServer`, listening beside a frontend socket that only accepts.
struct Engine {
    frontend: PathBuf,
    flags: Arc<FeatureFlagsStore>,
    /// Calls that reached the service handler.
    reads: Arc<AtomicUsize>,
    server: RunningServer,
    frontend_task: tokio::task::JoinHandle<()>,
}

impl Engine {
    async fn start(dir: &Path, db: WorkDb) -> Self {
        let frontend = dir.join("engine.sock");
        let frontend_task = bind_dummy_frontend(&frontend).await;
        let flags = Arc::new(FeatureFlagsStore::new(dir.join("flags.toml")));
        let reads = Arc::new(AtomicUsize::new(0));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let operator = OperatorServices::new(Arc::new(TestRuntime {
            db: db.clone(),
            flags: flags.clone(),
            reads: reads.clone(),
        }));
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(dir.join("engine.grpc.sock"))
                .config(
                    ClientApiConfig::builder()
                        .listen("127.0.0.1:0")
                        .tls_dir(dir.join("tls"))
                        .build(),
                )
                .fixture(true)
                .auth(ClientAuthStore::open(db).unwrap())
                .flags(flags.clone())
                .classify(Arc::new(|_| LocalPeerClass::Operator))
                .status(status_rx)
                .local_admission(Arc::new(AllowAll))
                .extra_services(vec![Arc::new(operator)])
                .build(),
        )
        .await
        .unwrap();
        Self {
            frontend,
            flags,
            reads,
            server,
            frontend_task,
        }
    }

    fn set_switch(&self, on: bool) {
        self.flags.set(CLIENT_OPERATOR_API_FLAG, on).unwrap();
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    async fn stop(self) {
        self.server.shutdown().await;
        self.frontend_task.abort();
    }
}

fn seed_fixture(dir: &Path) -> (WorkDb, String, String) {
    let db = WorkDb::open(dir.join("state.db")).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Switch Parity")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let project_with_plan = db
        .fixture_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project with plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let with_plan = db
        .list_tasks(&product.id, Some(&project_with_plan.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let project_without_plan = db
        .fixture_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project without plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let without_plan = db
        .list_tasks(&product.id, Some(&project_without_plan.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(with_plan.id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/42', pr_head_sha = 'abcdef123456' WHERE id = ?1",
            [&with_plan.id],
        )
        .unwrap();
    let plan = ProjectPlan {
        entries: vec![ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: Some("foundation".into()),
            title: "Operator API foundation".into(),
            kind: TaskKind::ProjectTask,
            deliverables: vec!["Caller policy".into(), "Shared client".into()],
            likely_changed_files: vec!["tools/boss/bossctl/src/api_client.rs".into()],
            estimated_changed_files: 30,
            estimated_changed_lines: 1450,
            generated_deletions: None,
            effort: EffortLevel::Large,
            reasoning: "Shared foundation".into(),
            description: "First slice".into(),
            ordinal: Some(1),
            deferred: false,
        }],
        edges: Vec::new(),
        merge_order_hints: Vec::new(),
        confidence: Confidence::High,
        notes: "Parity fixture".into(),
    };
    let payload = ProjectPlanProposalPayload {
        design_task_id: with_plan.id.clone(),
        submitted_execution_id: execution.id.clone(),
        pr_url: Some("https://github.com/spinyfin/mono/pull/42".into()),
        pr_head_sha: Some("abcdef123456".into()),
        plan,
    };
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &with_plan.id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "parity-plan-1",
        })
        .unwrap()
        .unwrap();
    assert_eq!(submitted.proposal.state, ProposalState::Applied);
    (db, with_plan.id, without_plan.id)
}

async fn bind_dummy_frontend(path: &Path) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    })
}

/// Run `bossctl --no-retry <args>` with only the given engine environment.
async fn bossctl(args: &[&str], env: &[(&str, &Path)]) -> std::process::Output {
    bossctl_with_home(args, env, false).await
}

async fn bossctl_with_home(args: &[&str], env: &[(&str, &Path)], unset_home: bool) -> std::process::Output {
    let mut cmd = tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap());
    if unset_home {
        cmd.env_remove("HOME").env_remove("BOSS_RUNTIME_DIR");
    }
    for name in [
        "BOSS_SOCKET_PATH",
        "BOSS_DB_PATH",
        "BOSS_RUN_ID",
        "BOSS_ENGINE_PID_PATH",
        "BOSS_ENGINE_CONTROL_TOKEN_PATH",
    ] {
        cmd.env_remove(name);
    }
    cmd.envs(env.iter().copied());
    cmd.arg("--no-retry").args(args).kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
        .await
        .expect("bossctl timed out")
        .unwrap()
}

async fn run_bossctl(frontend_socket: &Path, state_root: &Path, task_id: &str, json: bool) -> std::process::Output {
    let mut args = vec!["--socket-path", frontend_socket.to_str().unwrap()];
    if json {
        args.push("--json");
    }
    args.extend([
        "work",
        "project-plan",
        task_id,
        "--state-root",
        state_root.to_str().unwrap(),
    ]);
    bossctl(&args, &[]).await
}

#[tokio::test]
async fn project_plan_output_matches_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (db, with_plan, without_plan) = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), db).await;

    for (task_id, json) in [
        (with_plan.as_str(), false),
        (with_plan.as_str(), true),
        (without_plan.as_str(), false),
        (without_plan.as_str(), true),
    ] {
        engine.set_switch(true);
        let reads_before_on = engine.reads();
        let on = run_bossctl(&engine.frontend, dir.path(), task_id, json).await;
        assert!(
            on.status.success(),
            "on stderr: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        assert_eq!(engine.reads(), reads_before_on + 1);

        engine.set_switch(false);
        let reads_before_off = engine.reads();
        let off = run_bossctl(&engine.frontend, dir.path(), task_id, json).await;
        assert!(
            off.status.success(),
            "off stderr: {}",
            String::from_utf8_lossy(&off.stderr)
        );
        assert_eq!(engine.reads(), reads_before_off, "the kill switch must refuse the call");

        assert_eq!(on.status.code(), off.status.code());
        assert_eq!(
            String::from_utf8_lossy(&on.stdout),
            String::from_utf8_lossy(&off.stdout),
            "stdout mismatch for task_id={task_id} json={json}"
        );
    }

    engine.stop().await;
}

#[tokio::test]
async fn project_plan_unresolvable_id_matches_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _with_plan, _without_plan) = seed_fixture(dir.path());
    let engine = Engine::start(dir.path(), db).await;

    for (id, expected) in [
        ("T-999999", "could not resolve id T-999999"),
        ("", "invalid design_task_id"),
    ] {
        for json in [false, true] {
            engine.set_switch(true);
            let on = run_bossctl(&engine.frontend, dir.path(), id, json).await;
            assert!(
                !on.status.success(),
                "on stderr: {}",
                String::from_utf8_lossy(&on.stderr)
            );
            assert!(on.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&on.stderr).contains(expected),
                "on stderr: {}",
                String::from_utf8_lossy(&on.stderr)
            );

            engine.set_switch(false);
            let off = run_bossctl(&engine.frontend, dir.path(), id, json).await;
            assert!(
                !off.status.success(),
                "off stderr: {}",
                String::from_utf8_lossy(&off.stderr)
            );
            assert!(off.stdout.is_empty());

            assert_eq!(on.status.code(), off.status.code());
            assert_eq!(on.stderr, off.stderr, "stderr mismatch for id={id:?} json={json}");
        }
    }

    engine.stop().await;
}

#[tokio::test]
async fn socket_and_state_overrides_select_one_engine_or_are_refused() {
    let engine_dir = tempfile::tempdir().unwrap();
    let (db, with_plan, _without_plan) = seed_fixture(engine_dir.path());
    let engine = Engine::start(engine_dir.path(), db).await;
    // A different database, with no engine beside it and none of the plans.
    let other = tempfile::tempdir().unwrap();
    let other_db = other.path().join("state.db");
    drop(WorkDb::open(other_db.clone()).unwrap());

    let socket = engine.frontend.to_str().unwrap();
    let engine_root = engine_dir.path().to_str().unwrap();
    let other_root = other.path().to_str().unwrap();
    let other_socket = other.path().join("engine.sock");
    let command = ["work", "project-plan", with_plan.as_str()];
    let stderr = |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    let socket_only = bossctl(&[["--socket-path", socket].as_slice(), &command].concat(), &[]).await;
    assert!(socket_only.status.success(), "{}", stderr(&socket_only));
    assert_eq!(engine.reads(), 1);

    // --state-root alone picks the engine in that directory, over the environment.
    let root_args = [command.as_slice(), &["--state-root", engine_root]].concat();
    let root_only = bossctl(&root_args, &[("BOSS_SOCKET_PATH", &other_socket)]).await;
    assert!(root_only.status.success(), "{}", stderr(&root_only));
    assert_eq!(engine.reads(), 2);
    assert_eq!(root_only.stdout, socket_only.stdout);

    // BOSS_DB_PATH must not silently answer from the live state.db when it
    // names a different file beside the engine's socket.
    let backup_db = engine_dir.path().join("backup.db");
    drop(WorkDb::open(backup_db.clone()).unwrap());
    let backup_only = bossctl(&command, &[("BOSS_DB_PATH", backup_db.as_path())]).await;
    assert!(!backup_only.status.success() && backup_only.stdout.is_empty());
    assert!(
        stderr(&backup_only).contains("--socket-path"),
        "{}",
        stderr(&backup_only)
    );
    assert_eq!(engine.reads(), 2, "a refused command must not reach the engine");

    let no_engine = bossctl(&[command.as_slice(), &["--state-root", other_root]].concat(), &[]).await;
    assert!(!no_engine.status.success() && no_engine.stdout.is_empty());
    assert!(
        stderr(&no_engine).contains("no engine socket"),
        "{}",
        stderr(&no_engine)
    );

    let flags_conflict = [
        ["--socket-path", socket].as_slice(),
        &command,
        &["--state-root", other_root],
    ]
    .concat();
    let database_conflict = [["--socket-path", socket].as_slice(), &command].concat();
    for on in [true, false] {
        engine.set_switch(on);
        for (args, env) in [
            (&flags_conflict, None),
            (&database_conflict, Some(("BOSS_DB_PATH", other_db.as_path()))),
        ] {
            let output = bossctl(args, env.as_slice()).await;
            assert!(!output.status.success() && output.stdout.is_empty());
            assert!(stderr(&output).contains("conflicting targets"), "{}", stderr(&output));
        }
    }
    assert_eq!(engine.reads(), 2, "a refused command must not reach the engine");

    engine.stop().await;
}

#[tokio::test]
async fn unknown_operation_returns_unimplemented_without_db_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, with_plan, _without_plan) = seed_fixture(dir.path());
    let frontend = dir.path().join("engine.sock");
    let grpc = dir.path().join("engine.grpc.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;

    // Serve an empty gRPC router to simulate an older engine without WorkCatalogService.
    let listener = tokio::net::UnixListener::bind(&grpc).unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_routes(tonic::service::Routes::builder().routes())
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );

    let output = run_bossctl(&frontend, dir.path(), &with_plan, true).await;
    assert!(!output.status.success(), "expected UNIMPLEMENTED failure");
    assert!(output.stdout.is_empty(), "must not fall back to state.db");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the running engine is older than this bossctl; restart it"),
        "unexpected stderr: {stderr}"
    );

    server.abort();
    frontend_task.abort();
}

#[tokio::test]
async fn missing_api_socket_reports_clear_error_without_db_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, with_plan, _without_plan) = seed_fixture(dir.path());
    let frontend = dir.path().join("engine.sock");
    let grpc: PathBuf = dir.path().join("engine.grpc.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;

    let output = run_bossctl(&frontend, dir.path(), &with_plan, false).await;
    assert!(!output.status.success(), "expected missing-API-socket failure");
    assert!(output.stdout.is_empty(), "must not fall back to state.db");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(frontend.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains(grpc.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("missing or unavailable"), "{stderr}");

    frontend_task.abort();
}
