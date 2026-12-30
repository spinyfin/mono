//! Real-tmux integration coverage for the local worker recovery path.
//!
//! The fixture enters through `start_worker`, so it creates an actual private
//! tmux server and uses the same durable spawn ordering as a local worker.
//! Its substituted login shell continuously redraws and changes the terminal
//! title without producing a driver event. The test then simulates an engine
//! restart through tmux adoption and drives the production stale-reap and
//! orphan-redispatch passes with short, injected time windows.

use boss_engine::CoreCoordinatorConstructors;
use boss_work_db_fixtures::WorkDbFixtures;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use boss_engine::app::SendToAppError;
use boss_engine::coordinator::ExecutionCoordinator;
use boss_engine::dispatch_events::RecordingDispatchEventSink;
use boss_engine::driver::ClaudeDriver;
use boss_engine::hold_registry::HoldRegistry;
use boss_engine::live_worker_state::LiveWorkerStateRegistry;
use boss_engine::orphan_sweep::run_one_pass_for_item_with_min_age;
use boss_engine::spawn_flow::{StartWorkerInput, TmuxWorkerHost, WorkerSpawner, start_worker};
use boss_engine::stale_worker_sweep::{
    StaleWorkerReaper, StaleWorkerSweepControls, StaleWorkerSweepTiming, StaleWorkerThresholds,
    TmuxWorkerTerminalInspector, WorkerTerminalInspector, run_one_pass_with_terminal_and_grace,
};
use boss_engine::tmux_adoption::run_adoption_pass;
use boss_engine::work::WorkDb;
use boss_engine::worker_readoption::NoopLiveWorkerConvergence;
use boss_engine::worker_registry::WorkerRegistry;
use boss_execution_contracts::{CubeClient, WorkerPool};
use boss_execution_contracts::{ExecutionRunner, RunOutcome};
use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};
use boss_protocol::{
    AttachWorkerPaneResult, CreateChoreInput, CreateProductInput, EngineToAppRequest, EngineToAppResponse,
    RequestExecutionInput, WorkerEvent,
};
use boss_tmux::{KillSessionOutcome, Tmux};
use tmux_fixture::{TmuxServerGuard, declared_tmux_binary, write_fixture_shell};

const REPAINTING_WORKER: &str = include_str!("fixtures/repainting-worker.sh");
const SHORT_WINDOW: Duration = Duration::from_secs(1);

#[tokio::test]
async fn teardown_detaches_a_real_viewer_and_preserves_other_sessions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let _home = boss_engine::driver::test_support::home_override(dir.path());
    let _shell = boss_engine::driver::test_support::shell_override(Path::new("/bin/bash"));
    let socket = dir.path().join("detach.sock");
    let program = declared_tmux_binary()?;
    let _guard = TmuxServerGuard::new(program.clone(), socket.clone());
    let tmux = Tmux::from_path_with_socket(&program, &socket)?;
    tmux.start_server_with_options(&[
        boss_tmux::OptionSetting {
            scope: boss_tmux::OptionScope::Server,
            option: "exit-empty",
            value: "off",
        },
        boss_tmux::OptionSetting {
            scope: boss_tmux::OptionScope::Server,
            option: "focus-events",
            value: "on",
        },
    ])
    .await?;
    for name in ["survivor", "viewed"] {
        tmux.new_session(&boss_tmux::NewSession {
            name: name.to_owned(),
            environment: [(
                "BOSS_SPAWN_TOKEN".to_owned(),
                format!("{}-{name}", dir.path().display()),
            )]
            .into(),
            working_directory: dir.path().to_path_buf(),
            command: "sleep 60".to_owned(),
        })
        .await?;
    }
    let mut viewer = tokio::process::Command::new(&program)
        .args(["-S"])
        .arg(&socket)
        .args(["-C", "attach-session", "-t", "viewed"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut attached = false;
    for _ in 0..100 {
        let output = tokio::process::Command::new(&program)
            .arg("-S")
            .arg(&socket)
            .args(["display-message", "-p", "-t", "viewed", "#{session_attached}"])
            .output()
            .await?;
        if output.status.success() && output.stdout == b"1\n" {
            attached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(attached, "the real viewer must attach before teardown");
    let viewer_pid = i32::try_from(viewer.id().expect("viewer is running"))?;
    // Keep the viewer from acknowledging detach. tmux's session_attached
    // count can already be zero here, but its tty/session must remain valid.
    assert_eq!(unsafe { libc::kill(viewer_pid, libc::SIGSTOP) }, 0);
    let reaper_tmux = tmux.clone();
    let viewed_token = format!("{}-viewed", dir.path().display());
    let reaper = tokio::spawn(async move { reaper_tmux.kill_session_verified("viewed", &viewed_token).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !reaper.is_finished(),
        "teardown must wait for the viewer's detach acknowledgement"
    );
    assert!(
        tmux.list_sessions()
            .await?
            .iter()
            .any(|session| session.name == "viewed")
    );
    assert_eq!(unsafe { libc::kill(viewer_pid, libc::SIGCONT) }, 0);
    assert_eq!(reaper.await??, KillSessionOutcome::Killed);
    let exit = tokio::time::timeout(Duration::from_secs(3), viewer.wait()).await??;
    assert!(exit.success(), "viewer should finish its detach handshake: {exit}");
    let remaining = tmux.list_sessions().await?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "survivor");
    Ok(())
}

#[tokio::test]
async fn reap_removes_a_reparented_background_shell_before_returning() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let _home = boss_engine::driver::test_support::home_override(dir.path());
    let _shell = boss_engine::driver::test_support::shell_override(Path::new("/bin/bash"));
    let socket = dir.path().join("background.sock");
    let program = declared_tmux_binary()?;
    let _guard = TmuxServerGuard::new(program.clone(), socket.clone());
    let tmux = Tmux::from_path_with_socket(&program, socket)?;
    tmux.start_private_server().await?;
    let pid_file = dir.path().join("background.pid");
    let background = format!(
        "echo $$ > {}; while :; do sleep 1; done",
        boss_tmux::quote_for_shell(&pid_file.to_string_lossy())
    );
    let launcher = format!(
        "import subprocess; subprocess.Popen(['/bin/bash', '-c', {}], start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)",
        serde_json::to_string(&background)?
    );
    let token = dir.path().to_string_lossy().to_string();
    tmux.new_session(&boss_tmux::NewSession {
        name: "background".to_owned(),
        environment: [("BOSS_SPAWN_TOKEN".to_owned(), token.clone())].into(),
        working_directory: dir.path().to_path_buf(),
        command: format!("python3 -c {}", boss_tmux::quote_for_shell(&launcher)),
    })
    .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&pid_file).is_ok_and(|pid| !pid.trim().is_empty())
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if !pid_file.exists() {
        bail!(
            "detached shell did not start: {}",
            tmux.capture_pane_with_history("background").await?
        );
    }
    let pid: i32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;
    let started = std::time::Instant::now();
    tmux.kill_session_verified("background", &token).await?;
    assert!(matches!(
        boss_engine::dead_pid_sweep::probe_pid(pid),
        boss_engine::dead_pid_sweep::PidStatus::Dead
    ));
    println!("detached tmux cleanup elapsed_ms={}", started.elapsed().as_millis());
    Ok(())
}

/// A worker's tool shell starts its own tmux server from a directory outside
/// the workspace and leaves a job running in one of its panes. The server
/// daemonizes, so neither it nor the job is a descendant of the worker's
/// pane, and neither has a working directory in the workspace. When the
/// worker's pane is then found absent, the reap must stop both before it
/// returns the lease.
#[tokio::test]
async fn observed_death_stops_a_worker_started_tmux_server_and_its_pane_job() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let scratch = temp.path().join("scratch");
    std::fs::create_dir(&scratch)?;
    // The other tests in this binary point the process-wide `SHELL` at their
    // own fixtures; tmux starts a pane's command with it.
    let _home = boss_engine::driver::test_support::home_override(temp.path());
    let _shell = boss_engine::driver::test_support::shell_override(Path::new("/bin/bash"));

    let work_db = Arc::new(WorkDb::open(temp.path().join("state.db"))?);
    let product = work_db.create_product(
        CreateProductInput::builder()
            .name("escaped tmux fixture")
            .repo_remote_url("https://example.invalid/escaped-tmux.git")
            .build(),
    )?;
    let chore = work_db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(product.id)
            .name("leave a tmux server behind")
            .autostart(true)
            .build(),
    )?;
    let execution =
        work_db.request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())?;
    work_db.start_execution_run_on_host_with_tmux_hosting(
        &execution.id,
        "worker-1",
        "fixture-repo",
        "fixture-lease",
        "fixture-workspace",
        workspace.to_str().expect("temporary workspace is UTF-8"),
        "local",
        true,
    )?;

    // What the tool shell ran: `tmux -S s new-session -d <job>`, inheriting
    // the run identity every worker process carries.
    let tmux_binary = declared_tmux_binary()?;
    let socket = scratch.join("s");
    let _server_guard = TmuxServerGuard::new(tmux_binary.clone(), socket.clone());
    let pid_file = scratch.join("job.pid");
    let job = format!(
        "echo $$ > {}; exec python3 -c 'import time; time.sleep(120)'",
        boss_tmux::quote_for_shell(&pid_file.to_string_lossy())
    );
    let started = std::process::Command::new(&tmux_binary)
        .arg("-S")
        .arg(&socket)
        .args(["new-session", "-d", "-c"])
        .arg(&scratch)
        .arg(&job)
        .current_dir(&scratch)
        .env_remove("TMUX")
        .env_remove("BOSS_SPAWN_TOKEN")
        .env("BOSS_RUN_ID", &execution.id)
        .output()?;
    if !started.status.success() {
        bail!(
            "worker-started tmux server did not start: {}",
            String::from_utf8_lossy(&started.stderr)
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&pid_file).is_ok_and(|pid| !pid.trim().is_empty())
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if !pid_file.exists() {
        bail!("the job in the worker-started tmux server did not start");
    }
    let job_pid: i32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;
    let server = std::process::Command::new(&tmux_binary)
        .arg("-S")
        .arg(&socket)
        .args(["display-message", "-p", "#{pid}"])
        .output()?;
    let server_pid: i32 = String::from_utf8(server.stdout)?.trim().parse()?;
    let dead = |pid| {
        matches!(
            boss_engine::dead_pid_sweep::probe_pid(pid),
            boss_engine::dead_pid_sweep::PidStatus::Dead
        )
    };
    assert!(
        !dead(job_pid) && !dead(server_pid),
        "fixture precondition: both are running"
    );

    // The worker's own pane is gone: its recorded shell pid no longer exists.
    let mut exited = std::process::Command::new("true").spawn()?;
    let worker_shell_pid = exited.id() as i32;
    exited.wait()?;
    let live_states = LiveWorkerStateRegistry::new();
    live_states.register_spawn(1, &execution.id, "claude-opus-4-7", worker_shell_pid, None);
    let cube = Arc::new(FixtureCube::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(
        work_db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        Arc::new(FixtureRunner),
    ));
    let events = RecordingDispatchEventSink::new();

    let reaped = boss_engine::dead_pid_sweep::reap_observed_worker_death(
        work_db.as_ref(),
        &live_states,
        coordinator,
        &events,
        cube.as_ref(),
        &execution.id,
        "pane-absent: tmux session gone and the recorded shell pid is dead",
    )
    .await;

    assert!(reaped);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(dead(job_pid) && dead(server_pid)) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(dead(server_pid), "the worker-started tmux server outlived the reap");
    assert!(dead(job_pid), "the job in its pane outlived the reap");
    assert_eq!(cube.released_leases.lock().unwrap().as_slice(), ["fixture-lease"]);
    assert_eq!(work_db.get_execution(&execution.id)?.cube_lease_id, None);
    Ok(())
}

/// App facade for the production spawn path: it validates that the engine
/// attached a viewer to the tmux-owned worker and acknowledges that attach.
#[derive(Default)]
struct AttachingSpawner {
    registry: WorkerRegistry,
    attached_sessions: Mutex<Vec<String>>,
}

#[async_trait]
impl WorkerSpawner for AttachingSpawner {
    async fn send_to_app_request(
        &self,
        request: EngineToAppRequest,
        _timeout: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        match request {
            EngineToAppRequest::AttachWorkerPane(input) => {
                self.attached_sessions.lock().unwrap().push(input.session_name);
                Ok(EngineToAppResponse::AttachWorkerPane {
                    result: Ok(AttachWorkerPaneResult {}),
                })
            }
            other => panic!("tmux-hosted spawn must attach a viewer, got {other:?}"),
        }
    }

    fn worker_registry(&self) -> &WorkerRegistry {
        &self.registry
    }
}

/// Fresh engine-local state used after the simulated restart. Adoption must
/// rebuild this state entirely from the durable run and the live tmux session.
#[derive(Default)]
struct RestartSpawner {
    registry: WorkerRegistry,
    live_states: LiveWorkerStateRegistry,
}

#[async_trait]
impl WorkerSpawner for RestartSpawner {
    async fn send_to_app_request(
        &self,
        request: EngineToAppRequest,
        _timeout: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        panic!("tmux adoption must not ask the app to spawn or attach: {request:?}")
    }

    fn worker_registry(&self) -> &WorkerRegistry {
        &self.registry
    }

    fn live_worker_state_registry(&self) -> Option<&LiveWorkerStateRegistry> {
        Some(&self.live_states)
    }
}

/// The redispatch kick is intentionally inert in this fixture. The test
/// drives `orphan_sweep` directly after the pane has been reaped, avoiding a
/// real cube lease while preserving the production recovery ordering.
struct FixtureRunner;

#[async_trait]
impl ExecutionRunner for FixtureRunner {
    async fn run_execution(
        &self,
        _worker_id: &str,
        _execution: &boss_protocol::WorkExecution,
        _work_item: &boss_protocol::WorkItem,
        _workspace_path: &Path,
        _cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        bail!("the fixture must stop at redispatch, before a replacement worker is launched")
    }
}

/// Records the force-release issued after the token-verified tmux teardown.
#[derive(Default)]
struct FixtureCube {
    released_leases: Mutex<Vec<String>>,
}

#[async_trait]
impl CubeClient for FixtureCube {
    async fn ensure_repo(&self, _origin: &str) -> Result<CubeRepoHandle> {
        bail!("the fixture must not start a replacement cube lease")
    }

    async fn lease_workspace(
        &self,
        _repo_id: &str,
        _task: &str,
        _prefer_workspace_id: Option<&str>,
        _allow_dirty: bool,
        _exclude_workspace_ids: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        bail!("the fixture must not start a replacement cube lease")
    }

    async fn create_change(&self, _workspace_path: &Path, _title: &str) -> Result<CubeChangeHandle> {
        bail!("the fixture must not create a replacement cube change")
    }

    async fn goto_workspace(&self, _workspace_path: &Path, _pr: u64) -> Result<()> {
        bail!("the fixture must not reposition a workspace")
    }

    async fn release_workspace(&self, _lease_id: &str) -> Result<()> {
        Ok(())
    }

    async fn workspace_status(&self, _workspace_path: &Path) -> Result<CubeWorkspaceStatus> {
        bail!("the fixture does not query cube workspace status")
    }

    async fn heartbeat_lease(&self, _lease_id: &str, _ttl_seconds: Option<u64>) -> Result<()> {
        Ok(())
    }

    async fn force_release_lease(&self, lease_id: &str, _reason: Option<&str>) -> Result<()> {
        self.released_leases.lock().unwrap().push(lease_id.to_owned());
        Ok(())
    }

    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(Vec::new())
    }

    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(Vec::new())
    }
}

/// The production stale sweep delegates pane destruction to this adapter. It
/// uses the real `kill_session_verified` primitive before the sweep releases
/// the pool slot and cube lease.
struct FixtureTmuxReaper {
    tmux: Tmux,
    session_name: String,
    spawn_token: String,
    reaped: Mutex<Vec<String>>,
}

#[async_trait]
impl StaleWorkerReaper for FixtureTmuxReaper {
    async fn reap_worker(&self, execution_id: &str) {
        let outcome = self
            .tmux
            .kill_session_verified(&self.session_name, &self.spawn_token)
            .await
            .expect("token-verified tmux fixture teardown");
        assert_eq!(outcome, KillSessionOutcome::Killed);
        self.reaped.lock().unwrap().push(execution_id.to_owned());
    }
}

async fn wait_for_repaint(tmux: &Tmux, session_name: &str) -> Result<(i64, String)> {
    let first_activity = tmux
        .display_message(session_name, boss_tmux::DisplayField::WindowActivity)
        .await?
        .trim()
        .parse::<i64>()?;
    for _ in 0..4 {
        tokio::time::sleep(SHORT_WINDOW).await;
        let activity = tmux
            .display_message(session_name, boss_tmux::DisplayField::WindowActivity)
            .await?
            .trim()
            .parse::<i64>()?;
        let captured = tmux.capture_pane(session_name).await?;
        if activity > first_activity && captured.contains("boss-repainting-fixture-title") {
            return Ok((activity, captured));
        }
    }
    Err(anyhow!(
        "fixture did not repaint its tmux window within the short integration window"
    ))
}

#[tokio::test]
async fn production_tmux_recovery_ignores_repaint_and_process_title_then_redispatches() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let repainting_shell = write_fixture_shell(temp.path(), "repainting-worker.sh", REPAINTING_WORKER)?;
    let _home = boss_engine::driver::test_support::home_override(&home);
    let _shell = boss_engine::driver::test_support::shell_override(&repainting_shell);

    let work_db = Arc::new(WorkDb::open(temp.path().join("state.db"))?);
    let product = work_db.create_product(
        CreateProductInput::builder()
            .name("tmux recovery fixture")
            .repo_remote_url("https://example.invalid/tmux-recovery.git")
            .build(),
    )?;
    let chore = work_db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(product.id)
            .name("exercise tmux recovery")
            .autostart(true)
            .build(),
    )?;
    let execution =
        work_db.request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())?;
    work_db.start_execution_run_on_host_with_tmux_hosting(
        &execution.id,
        "worker-1",
        "fixture-repo",
        "fixture-lease",
        "fixture-workspace",
        workspace.to_str().expect("temporary workspace is UTF-8"),
        "local",
        true,
    )?;

    let tmux_socket = temp.path().join("private.tmux.sock");
    let tmux_binary = declared_tmux_binary()?;
    let tmux = Tmux::from_path_with_socket(tmux_binary.clone(), &tmux_socket)?;
    let _tmux_server_guard = TmuxServerGuard::new(tmux_binary, tmux_socket);
    let session_name = "boss-worker-1-recovery-fixture".to_owned();
    let spawn_store: Arc<dyn boss_engine::spawn_flow::TmuxSpawnStore> = work_db.clone();
    let attaching_spawner = AttachingSpawner::default();
    let started = start_worker(
        &attaching_spawner,
        StartWorkerInput::builder()
            .run_id(execution.id.clone())
            .lease_id("fixture-lease")
            .slot_id(1)
            .workspace_path(workspace.clone())
            .events_socket_path(temp.path().join("events.sock"))
            .boss_event_path(PathBuf::from("/usr/bin/true"))
            .initial_input("fixture prompt")
            .title_summary("repainting fixture")
            .task_title("exercise tmux recovery")
            .model("claude-opus-4-7")
            .execution_kind("chore_implementation")
            .pool("main")
            .task_kind("chore")
            .driver(Arc::new(ClaudeDriver))
            .tmux_host(TmuxWorkerHost::new(tmux.clone(), spawn_store, session_name.clone()))
            .build(),
        SHORT_WINDOW,
    )
    .await?;
    assert!(started.shell_pid > 0);
    assert_eq!(
        attaching_spawner.attached_sessions.lock().unwrap().as_slice(),
        [session_name.as_str()]
    );
    let spawned_run = work_db
        .tmux_run_for_execution(&execution.id)?
        .expect("production spawn must durably record the private tmux identity");
    assert_eq!(spawned_run.tmux_session_name, session_name);

    let (_, captured) = wait_for_repaint(&tmux, &session_name).await?;
    assert!(captured.contains("boss-repainting-fixture-title"));

    let cube = Arc::new(FixtureCube::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(
        work_db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        Arc::new(FixtureRunner),
    ));
    let events = RecordingDispatchEventSink::new();
    let restart_spawner = RestartSpawner::default();
    let adoption = run_adoption_pass(
        work_db.as_ref(),
        &tmux,
        coordinator.as_ref(),
        &restart_spawner,
        &NoopLiveWorkerConvergence,
        &events,
    )
    .await;
    assert!(adoption.adopted_execution_ids.contains(&execution.id));
    assert_eq!(restart_spawner.live_states.snapshot().len(), 1);

    let inspector = TmuxWorkerTerminalInspector::new(work_db.clone(), tmux.clone(), None);
    let terminal = inspector
        .inspect(&execution.id)
        .await?
        .expect("adopted fixture has terminal identity");
    let boss_engine::stale_worker_sweep::TerminalLiveness::Alive {
        pane_current_command,
        window_activity_epoch_secs,
        ..
    } = terminal
    else {
        bail!("repainting fixture unexpectedly died before stale recovery")
    };
    assert_ne!(pane_current_command.as_deref(), Some("claude"));
    assert!(window_activity_epoch_secs.is_some());

    restart_spawner.live_states.apply_event(
        1,
        &WorkerEvent::PreToolUse {
            session_id: "fixture-session".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
        },
    );
    restart_spawner.live_states.apply_event(
        1,
        &WorkerEvent::PostToolUse {
            session_id: "fixture-session".to_owned(),
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({}),
            tool_response: serde_json::json!({}),
        },
    );
    tokio::time::sleep(SHORT_WINDOW).await;

    let reaper = FixtureTmuxReaper {
        tmux: tmux.clone(),
        session_name: spawned_run.tmux_session_name,
        spawn_token: spawned_run.tmux_spawn_token,
        reaped: Mutex::new(Vec::new()),
    };
    let holds = HoldRegistry::new();
    let outcome = run_one_pass_with_terminal_and_grace(
        work_db.as_ref(),
        &restart_spawner.live_states,
        Some(&inspector),
        coordinator.clone(),
        &events,
        StaleWorkerSweepControls {
            reaper: &reaper,
            hold_registry: &holds,
            cube_client: cube.as_ref(),
        },
        StaleWorkerSweepTiming {
            thresholds: StaleWorkerThresholds {
                stale_threshold_secs: 0,
                auto_reap_threshold_secs: 0,
            },
            startup_grace_secs: 0,
        },
    )
    .await;
    assert_eq!(
        outcome.reaped, 1,
        "repainting/title changes must not veto semantic stale recovery"
    );
    assert_eq!(reaper.reaped.lock().unwrap().as_slice(), [execution.id.as_str()]);
    assert!(
        tmux.list_sessions().await?.is_empty(),
        "token-verified teardown removes the private session"
    );
    assert_eq!(cube.released_leases.lock().unwrap().as_slice(), ["fixture-lease"]);
    assert!(coordinator.worker_pool().has_idle_worker().await);

    // The candidate query intentionally uses a strict timestamp comparison;
    // advance beyond the terminal-write second while retaining a test-local
    // zero-second configured minimum age.
    tokio::time::sleep(SHORT_WINDOW).await;
    assert!(
        work_db.list_orphan_active_candidates(0)?.contains(&chore.id),
        "reaped auto-start chore must become eligible for controlled redispatch"
    );
    let redispatch = run_one_pass_for_item_with_min_age(
        work_db.as_ref(),
        coordinator,
        &events,
        &NoopLiveWorkerConvergence,
        &chore.id,
        0,
    )
    .await;
    assert_eq!(redispatch.redispatched, 1);
    let executions = work_db.list_executions(Some(&chore.id))?;
    assert!(
        executions
            .iter()
            .any(|candidate| candidate.id != execution.id && candidate.status.as_str() == "ready"),
        "orphan recovery must create a fresh ready execution"
    );

    Ok(())
}

#[tokio::test]
async fn private_server_scrubs_stale_global_boss_env_and_session_sees_current_app_pid() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let _home = boss_engine::driver::test_support::home_override(dir.path());
    let _shell = boss_engine::driver::test_support::shell_override(Path::new("/bin/bash"));
    let socket = dir.path().join("env-hygiene.sock");
    let program = declared_tmux_binary()?;
    let _guard = TmuxServerGuard::new(program.clone(), socket.clone());

    // Simulate a long-lived tmux server started by an earlier app/engine launch
    // whose environment leaked into tmux's server-wide global table.
    let seed = tokio::process::Command::new(&program)
        .arg("-S")
        .arg(&socket)
        .args([
            "start-server",
            ";",
            "set-option",
            "-s",
            "exit-empty",
            "off",
            ";",
            "set-environment",
            "-g",
            "BOSS_APP_PID",
            "13280",
            ";",
            "set-environment",
            "-g",
            "BOSS_BIN_DIR",
            "/stale/app/bin",
        ])
        .env("BOSS_APP_PID", "13280")
        .env("BOSS_BIN_DIR", "/stale/app/bin")
        .output()
        .await?;
    assert!(seed.status.success(), "{}", String::from_utf8_lossy(&seed.stderr));

    let tmux = Tmux::from_path_with_socket(&program, &socket)?;
    tmux.start_private_server().await?;

    let global_env = tokio::process::Command::new(&program)
        .arg("-S")
        .arg(&socket)
        .args(["show-environment", "-g"])
        .output()
        .await?;
    assert!(
        global_env.status.success(),
        "{}",
        String::from_utf8_lossy(&global_env.stderr)
    );
    let global_text = String::from_utf8_lossy(&global_env.stdout);
    assert!(
        !global_text.lines().any(|line| line.starts_with("BOSS_APP_PID=")),
        "start_private_server must scrub stale global BOSS_APP_PID: {global_text}"
    );
    assert!(
        !global_text.lines().any(|line| line.starts_with("BOSS_BIN_DIR=")),
        "start_private_server must scrub stale global BOSS_BIN_DIR: {global_text}"
    );

    // A worker session that sets no BOSS_APP_PID must not inherit the stale 13280 value,
    // while a coordinator session spawned after an app restart sees the new app PID (96758).
    let worker_env_file = dir.path().join("worker.env");
    tmux.new_session(&boss_tmux::NewSession {
        name: "worker-after-restart".to_owned(),
        environment: [("BOSS_SPAWN_TOKEN".to_owned(), "tok-worker".to_owned())].into(),
        working_directory: dir.path().to_path_buf(),
        command: format!(
            "printf '%s|%s' \"${{BOSS_APP_PID:-unset}}\" \"${{BOSS_BIN_DIR:-unset}}\" > {}",
            boss_tmux::quote_for_shell(&worker_env_file.to_string_lossy())
        ),
    })
    .await?;

    let coord_env_file = dir.path().join("coordinator.env");
    tmux.new_session(&boss_tmux::NewSession {
        name: "coordinator-after-restart".to_owned(),
        environment: [
            ("BOSS_SPAWN_TOKEN".to_owned(), "tok-coord".to_owned()),
            ("BOSS_APP_PID".to_owned(), "96758".to_owned()),
        ]
        .into(),
        working_directory: dir.path().to_path_buf(),
        command: format!(
            "printf '%s|%s' \"${{BOSS_APP_PID:-unset}}\" \"${{BOSS_BIN_DIR:-unset}}\" > {}",
            boss_tmux::quote_for_shell(&coord_env_file.to_string_lossy())
        ),
    })
    .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while (!worker_env_file.exists() || !coord_env_file.exists()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(std::fs::read_to_string(&worker_env_file)?, "unset|unset");
    assert_eq!(std::fs::read_to_string(&coord_env_file)?, "96758|unset");

    // Re-registering a restarted app updates the session table in place.
    tmux.set_environment("coordinator-after-restart", "BOSS_APP_PID", Some("99901"))
        .await?;
    assert_eq!(
        tmux.show_environment("coordinator-after-restart", "BOSS_APP_PID")
            .await?
            .as_deref(),
        Some("99901")
    );
    Ok(())
}
